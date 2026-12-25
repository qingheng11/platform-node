use super::*;
use platform_node_link::{PrepareState, PrepareStatus};

mod tickets;
pub use tickets::RuntimeTicketJob;
use tickets::TicketPreparation;

// The node allows six hours for transfer and verification. Leave time for the final heartbeat.
const PREPARE_TTL: Duration = Duration::from_secs(6 * 3600 + 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskState {
    Warm,
    Cached,
    AvailableToPrepare,
    Preparing,
    Failed,
    TimedOut,
    Unavailable,
}

pub(super) struct Preparation {
    pub(super) id: Uuid,
    node: usize,
    run: Run,
    deadline: Instant,
    terminal: Option<DiskState>,
    ticket: Option<TicketPreparation>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PreparationWait {
    None,
    Pull(Uuid),
    Verified,
}

impl Node {
    pub(super) fn web_inventory(&self, plan: &str, now: Instant) -> Option<&Inventory> {
        if self.draining || self.endpoint.is_none() || !self.allows_plan(plan) {
            return None;
        }
        self.fresh(now)
    }

    pub(super) fn confirmed_disk(inventory: &Inventory, plan: &str) -> Option<DiskState> {
        let present = inventory
            .plan_assets
            .as_ref()
            .map(|map| map.get(plan) == Some(&true));
        if present != Some(false)
            && inventory.models.iter().any(|model| {
                model.plan == plan
                    && model.instance.phase == "ready"
                    && !model.unloading
                    && model.calibration_error.is_none()
            })
        {
            Some(DiskState::Warm)
        } else {
            (present == Some(true)).then_some(DiskState::Cached)
        }
    }

    pub(super) fn can_pull(&self, inventory: &Inventory, plan: &str) -> bool {
        inventory
            .plan_assets
            .as_ref()
            .is_some_and(|map| map.get(plan) != Some(&true))
            && (self.prepare_plans.iter().any(|p| p == plan)
                || self.source_plans.contains_key(plan))
            && !self
                .prepare_status
                .as_ref()
                .is_some_and(|s| s.model == plan && matches!(s.state, PrepareState::Failed))
    }
}

impl Preparation {
    fn state(&self, plan: &str, nodes: &[Node], now: Instant) -> DiskState {
        if let Some(state) = self.terminal {
            return state;
        }
        let node = &nodes[self.node];
        let Some(inventory) = node
            .web_inventory(plan, now)
            .filter(|inv| inv.run == self.run)
        else {
            return DiskState::Unavailable;
        };
        if let Some(state) = Node::confirmed_disk(inventory, plan) {
            return state;
        }
        if self.deadline <= now {
            return DiskState::TimedOut;
        }
        if node
            .prepare_status
            .as_ref()
            .is_some_and(|s| s.model == plan && matches!(s.state, PrepareState::Failed))
        {
            return DiskState::Failed;
        }
        if !node.can_pull(inventory, plan) {
            return DiskState::Unavailable;
        }
        DiskState::Preparing
    }
}

impl Scheduler {
    pub fn update_prepare_report(
        &mut self,
        index: usize,
        plans: Vec<String>,
        source_plans: Vec<String>,
        status: Option<PrepareStatus>,
        runtime_ticket_supported: bool,
    ) {
        let node = &mut self.nodes[index];
        node.runtime_ticket_supported = runtime_ticket_supported;
        node.prepare_plans = plans
            .into_iter()
            .filter(|plan| node.allows_plan(plan))
            .collect();
        node.source_plans = source_plans
            .into_iter()
            .filter(|plan| node.allows_plan(plan) && !node.prepare_plans.contains(plan))
            .filter_map(|plan| {
                self.sources
                    .get(&plan)
                    .filter(|source| source.runtime_ticket.is_none() || runtime_ticket_supported)
                    .map(|source| (plan, source.streaming))
            })
            .collect();
        node.prepare_status = status.filter(|report| node.allows_plan(&report.model));
        self.refresh_published_sources();
    }

    pub fn update_published_acceptance(&mut self, index: usize, accepted: bool) {
        self.nodes[index].accept_published_models = accepted;
    }

    pub(super) fn refresh_published_sources(&mut self) {
        let published: Vec<_> = self
            .catalog
            .models
            .iter()
            .filter(|model| model.enabled)
            .filter_map(|model| {
                self.sources.get(&model.plan).map(|source| {
                    (
                        model.plan.clone(),
                        source.streaming,
                        source.runtime_ticket.is_some(),
                    )
                })
            })
            .collect();
        for node in &mut self.nodes {
            if !node.accept_published_models {
                continue;
            }
            node.source_plans
                .retain(|plan, _| node.config.plans.contains(plan));
            for (plan, streaming, ticketed) in &published {
                if !ticketed || node.runtime_ticket_supported {
                    node.source_plans.insert(plan.clone(), *streaming);
                }
            }
        }
    }

    fn confirmed_cache(
        &self,
        plan: &str,
        mode: Option<web::Mode>,
        streaming: bool,
        now: Instant,
    ) -> Option<DiskState> {
        self.nodes
            .iter()
            .filter_map(|node| {
                let inventory = node.web_inventory(plan, now)?;
                let capabilities = Node::capabilities(inventory, plan);
                if (streaming && !capabilities.streaming)
                    || mode.is_some_and(|mode| !capabilities.supports(mode))
                {
                    return None;
                }
                Node::confirmed_disk(inventory, plan)
            })
            .max_by_key(|state| *state == DiskState::Warm)
    }

    fn pull_candidate(
        &self,
        plan: &str,
        mode: Option<web::Mode>,
        streaming: bool,
        now: Instant,
    ) -> Option<usize> {
        self.nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                let inventory = node.web_inventory(plan, now)?;
                let streams = Node::capabilities(inventory, plan).streaming
                    || node.source_plans.get(plan) == Some(&true);
                let capabilities = self.node_capabilities(node, plan, now)?;
                if !node.can_pull(inventory, plan)
                    || (streaming && !streams)
                    || mode.is_some_and(|mode| !capabilities.supports(mode))
                {
                    return None;
                }
                let running = node
                    .prepare_status
                    .as_ref()
                    .filter(|s| matches!(s.state, PrepareState::Running));
                if running.is_some_and(|s| s.model != plan)
                    || self.preparations.iter().any(|(p, prep)| {
                        prep.node == index
                            && prep.run == inventory.run
                            && match prep.state(p, &self.nodes, now) {
                                DiskState::Preparing => p != plan,
                                DiskState::TimedOut => p == plan,
                                _ => false,
                            }
                    })
                {
                    return None;
                }
                let headroom = inventory
                    .gpus
                    .iter()
                    .filter_map(|g| g.free_bytes)
                    .max()
                    .unwrap_or(0);
                Some((
                    (
                        running.is_some(),
                        streams,
                        std::cmp::Reverse(self.active_count(index)),
                        headroom,
                        std::cmp::Reverse(index),
                    ),
                    index,
                ))
            })
            .max_by_key(|(score, _)| *score)
            .map(|(_, index)| index)
    }

    pub(super) fn web_mode_available(&self, plan: &str, streaming: bool, now: Instant) -> bool {
        if self.nodes.iter().any(|node| {
            node.web_inventory(plan, now).is_some_and(|data| {
                node.has_assets(data, plan)
                    && (!streaming || Node::capabilities(data, plan).streaming)
            })
        }) {
            return true;
        }
        if let Some(prep) = self
            .preparations
            .get(plan)
            .filter(|p| p.state(plan, &self.nodes, now) == DiskState::Preparing)
        {
            return !streaming
                || self.nodes[prep.node].source_plans.get(plan) == Some(&true)
                || self.nodes[prep.node]
                    .fresh(now)
                    .is_some_and(|inv| Node::capabilities(inv, plan).streaming);
        }
        self.pull_candidate(plan, None, streaming, now).is_some()
    }

    fn preparation_state(&self, plan: &str, now: Instant) -> Option<DiskState> {
        self.preparations
            .get(plan)
            .map(|p| p.state(plan, &self.nodes, now))
    }

    pub fn disk_status(&self, plan: &str, now: Instant) -> DiskState {
        if let Some(state) = self.confirmed_cache(plan, None, false, now) {
            return state;
        }
        let state = self.preparation_state(plan, now);
        match state {
            Some(state @ (DiskState::Preparing | DiskState::Failed | DiskState::TimedOut)) => state,
            _ if self.pull_candidate(plan, None, false, now).is_some() => {
                DiskState::AvailableToPrepare
            }
            _ => DiskState::Unavailable,
        }
    }

    pub fn prepare_disk(&mut self, plan: &str, streaming: bool, now: Instant) -> DiskState {
        self.prepare_disk_for(plan, None, streaming, now)
    }

    fn prepare_disk_for(
        &mut self,
        plan: &str,
        mode: Option<web::Mode>,
        streaming: bool,
        now: Instant,
    ) -> DiskState {
        if let Some(state) = self.confirmed_cache(plan, mode, streaming, now) {
            return state;
        }
        if self.preparation_state(plan, now) == Some(DiskState::Preparing) {
            return DiskState::Preparing;
        }
        if let Some(index) = self.pull_candidate(plan, mode, streaming, now) {
            let run = self.nodes[index]
                .fresh(now)
                .expect("fresh pull candidate")
                .run
                .clone();
            let ticket = (self.nodes[index].source_plans.contains_key(plan)
                && self
                    .sources
                    .get(plan)
                    .is_some_and(|source| source.runtime_ticket.is_some()))
            .then(|| {
                self.preparations
                    .get(plan)
                    .filter(|prior| prior.node == index && prior.run == run)
                    .and_then(|prior| prior.ticket.as_ref())
                    .map(TicketPreparation::restart)
                    .unwrap_or_default()
            });
            self.preparations.insert(
                plan.into(),
                Preparation {
                    id: Uuid::new_v4(),
                    node: index,
                    run,
                    deadline: now + PREPARE_TTL,
                    terminal: None,
                    ticket,
                },
            );
            return DiskState::Preparing;
        }
        self.disk_status(plan, now)
    }

    pub fn prepare_for(&self, index: usize, now: Instant) -> Option<String> {
        self.preparations.iter().find_map(|(plan, prep)| {
            (prep.node == index && prep.state(plan, &self.nodes, now) == DiskState::Preparing)
                .then(|| plan.clone())
        })
    }

    pub fn prepare_source_for(
        &self,
        index: usize,
        plan: &str,
        now: Instant,
    ) -> Option<platform_node_link::PrepareSource> {
        let node = &self.nodes[index];
        if !node.source_plans.contains_key(plan)
            || self.prepare_for(index, now).as_deref() != Some(plan)
            || node
                .prepare_status
                .as_ref()
                .is_some_and(|s| s.model == plan && s.state == PrepareState::Running)
        {
            return None;
        }
        self.sources
            .get(plan)
            .filter(|s| s.runtime_ticket.is_none())
            .map(|s| s.wire.clone())
    }

    pub fn source_matches_route(&self, plan: &str, model: &str, variant: &str) -> bool {
        self.sources
            .get(plan)
            .is_none_or(|s| s.model == model && s.variant == variant)
    }

    pub(super) fn refresh_preparations(&mut self, now: Instant) {
        for (plan, prep) in &mut self.preparations {
            if prep.terminal.is_none() {
                let state = prep.state(plan, &self.nodes, now);
                if state != DiskState::Preparing {
                    prep.terminal = Some(state);
                    if let Some(ticket) = &mut prep.ticket {
                        ticket.clear_pending();
                    }
                }
            }
        }
    }

    pub(super) fn wait_for_preparation(
        &mut self,
        plan: &str,
        web: Option<&WebTask>,
        now: Instant,
    ) -> PreparationWait {
        let Some(web) = web.filter(|w| w.platform_route) else {
            return PreparationWait::None;
        };
        let streaming = web.streaming.is_some();
        let mode = Some(web.mode.unwrap_or(web::Mode::Normal));
        match self.prepare_disk_for(plan, mode, streaming, now) {
            DiskState::Preparing | DiskState::TimedOut | DiskState::Failed => {
                PreparationWait::Pull(self.preparations[plan].id)
            }
            DiskState::Warm | DiskState::Cached
                if self.confirmed_cache(plan, mode, streaming, now).is_some() =>
            {
                PreparationWait::Verified
            }
            _ => PreparationWait::None,
        }
    }

    pub(super) fn poll_prepare_wait(&mut self, id: Uuid, now: Instant) -> bool {
        let task = &self.tasks[&id];
        let PreparationWait::Pull(attempt) = task.prepare_wait else {
            return true;
        };
        let streaming = task.web.as_ref().is_some_and(|web| web.streaming.is_some());
        let mode = task
            .web
            .as_ref()
            .map(|web| web.mode.unwrap_or(web::Mode::Normal));
        if self
            .confirmed_cache(&task.plan, mode, streaming, now)
            .is_some()
        {
            let task = self.tasks.get_mut(&id).expect("queued task");
            task.queued_at = now;
            task.prepare_wait = PreparationWait::Verified;
            return true;
        }
        let state = self
            .preparations
            .get(&task.plan)
            .filter(|p| p.id == attempt)
            .map(|p| p.state(&task.plan, &self.nodes, now));
        if state == Some(DiskState::Preparing) {
            self.queued.push_back(id);
            return false;
        }
        let terminal = State::Failed {
            error: match state {
                Some(DiskState::TimedOut) => "模型文件准备超时。",
                Some(DiskState::Failed) => "节点准备模型文件失败。",
                _ => "模型准备节点或所需运行能力已不可用。",
            }
            .into(),
        };
        if self.finish_waiting(id, terminal, now).is_err() {
            self.tasks.get_mut(&id).expect("queued task").retry_detail =
                Some("正在等待安全保存准备失败状态，任务尚未执行。".into());
            self.queued.push_back(id);
        }
        false
    }
}
