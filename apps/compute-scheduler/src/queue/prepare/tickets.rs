use super::*;
use crate::ticket::{IssueError, IssuedTicket, RuntimeBinding};
use platform_node_link::{PrepareSource, PrepareTicketRequest};

const MAX_TICKET_ATTEMPTS: u8 = 5;
const MIN_TICKET_LIFETIME: Duration = Duration::from_secs(20);

#[derive(Default)]
pub(super) struct TicketPreparation {
    bootstrap_sent: bool,
    last_offered: Option<String>,
    request: Option<String>,
    pending: bool,
    attempts: u8,
    retry_at: Option<Instant>,
    lease: Option<Lease>,
}

struct Lease {
    request: String,
    wire: PrepareSource,
    expires: Instant,
}

pub struct RuntimeTicketJob {
    pub binding: RuntimeBinding,
    plan: String,
    preparation: Uuid,
    node: usize,
    run: Run,
    request: String,
}

impl TicketPreparation {
    pub(super) fn restart(&self) -> Self {
        Self {
            bootstrap_sent: self.bootstrap_sent,
            last_offered: self.last_offered.clone(),
            ..Self::default()
        }
    }

    pub(super) fn clear_pending(&mut self) {
        self.request = None;
        self.lease = None;
        self.pending = false;
    }

    fn live_lease(&self, request: &str, now: Instant) -> Option<&Lease> {
        self.lease
            .as_ref()
            .filter(|lease| lease.request == request && lease.expires > now + MIN_TICKET_LIFETIME)
    }
}

impl Scheduler {
    pub fn prepare_reply_source(
        &mut self,
        index: usize,
        plan: &str,
        waiting: Option<&PrepareTicketRequest>,
        now: Instant,
    ) -> Option<PrepareSource> {
        let source = self.sources.get(plan)?;
        if source.runtime_ticket.is_none() {
            return self.prepare_source_for(index, plan, now);
        }
        let node = &self.nodes[index];
        let prep = self.preparations.get_mut(plan)?;
        if prep.node != index
            || !node.source_plans.contains_key(plan)
            || prep.state(plan, &self.nodes, now) != DiskState::Preparing
        {
            return None;
        }
        let ticket = prep.ticket.as_mut()?;
        let running = node
            .prepare_status
            .as_ref()
            .is_some_and(|status| status.model == plan && status.state == PrepareState::Running);
        let Some(waiting) = waiting else {
            ticket.request = None;
            if running {
                return None;
            }
            ticket.bootstrap_sent = true;
            return Some(source.wire.clone());
        };
        if !running || waiting.plan != plan {
            return None;
        }
        let hash = &waiting.source_sha256;
        let from_bootstrap = ticket.bootstrap_sent && hash == &source.wire.sha256;
        let from_offered_ticket = ticket.last_offered.as_ref() == Some(hash);
        let repeated_request = ticket
            .lease
            .as_ref()
            .is_some_and(|lease| &lease.request == hash);
        if !(from_bootstrap || from_offered_ticket || repeated_request) {
            return None;
        }
        ticket.request = Some(hash.clone());
        let wire = ticket.live_lease(hash, now)?.wire.clone();
        ticket.last_offered = Some(wire.sha256.clone());
        Some(wire)
    }

    pub fn claim_runtime_tickets(&mut self, now: Instant, slots: usize) -> Vec<RuntimeTicketJob> {
        let mut jobs = Vec::new();
        for (plan, prep) in &mut self.preparations {
            if jobs.len() == slots {
                break;
            }
            if prep.state(plan, &self.nodes, now) != DiskState::Preparing {
                continue;
            }
            let Some(ticket) = &mut prep.ticket else {
                continue;
            };
            let Some(request) = &ticket.request else {
                continue;
            };
            if ticket.pending || ticket.live_lease(request, now).is_some() {
                continue;
            }
            if ticket.attempts >= MAX_TICKET_ATTEMPTS {
                prep.terminal = Some(DiskState::Failed);
                ticket.clear_pending();
                continue;
            }
            if ticket.retry_at.is_some_and(|time| now < time) {
                continue;
            }
            let Some(binding) = self
                .sources
                .get(plan)
                .and_then(|s| s.runtime_ticket.clone())
            else {
                continue;
            };
            ticket.pending = true;
            ticket.attempts += 1;
            jobs.push(RuntimeTicketJob {
                binding,
                plan: plan.clone(),
                preparation: prep.id,
                node: prep.node,
                run: prep.run.clone(),
                request: request.clone(),
            });
        }
        jobs
    }

    pub fn finish_runtime_ticket(
        &mut self,
        job: RuntimeTicketJob,
        result: Result<IssuedTicket, IssueError>,
        now: Instant,
    ) {
        let Some(prep) = self.preparations.get_mut(&job.plan) else {
            return;
        };
        if prep.id != job.preparation || prep.node != job.node || prep.run != job.run {
            return;
        }
        let active = prep.state(&job.plan, &self.nodes, now) == DiskState::Preparing;
        let Some(ticket) = &mut prep.ticket else {
            return;
        };
        if !(active && ticket.pending) {
            return;
        }
        ticket.pending = false;
        if ticket.request.as_ref() != Some(&job.request) {
            return;
        }
        let job_id = job.preparation;
        let artifact_id = job.binding.artifact_id;
        let plan = &job.plan;
        let retry = match result {
            Ok(result) => {
                eprintln!(
                    "运行环境票据已签发 plan={plan} prepare_id={job_id} artifact_id={artifact_id} request_id={}",
                    result.request_id
                );
                let wall_time = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
                let duration = result.expires_at.signed_duration_since(wall_time);
                let wire = self
                    .sources
                    .get(plan)
                    .and_then(|s| s.with_ticket(result.download_url));
                if let (Some(wire), Ok(lifetime)) = (wire, duration.to_std()) {
                    if lifetime > MIN_TICKET_LIFETIME && wire.sha256 != job.request {
                        ticket.lease = Some(Lease {
                            request: job.request,
                            wire,
                            expires: now + lifetime,
                        });
                        ticket.retry_at = None;
                        return;
                    }
                }
                // An already-used or near-expiry URL cannot resume the pending pull.
                Some(Duration::from_secs(1))
            }
            Err(error) => {
                eprintln!(
                    "运行环境取票失败 plan={plan} prepare_id={job_id} artifact_id={artifact_id} request_id={} status={:?}",
                    error.request_id, error.status
                );
                error.retry_after
            }
        };
        if let Some(delay) = retry.filter(|_| ticket.attempts < MAX_TICKET_ATTEMPTS) {
            let delay = delay.max(Duration::from_secs(1 << (ticket.attempts - 1)));
            if let Some(next) = now.checked_add(delay).filter(|time| *time < prep.deadline) {
                ticket.retry_at = Some(next);
                return;
            }
        }
        prep.terminal = Some(DiskState::Failed);
        ticket.clear_pending();
    }
}
