use super::*;

impl Service {
    fn authorize_stream(
        &self,
        task: Uuid,
        attempt: Uuid,
        ticket: &str,
        peer: &str,
    ) -> Result<StreamLease, &'static str> {
        let mut cache = self.cache.lock().unwrap();
        if !cache.available || !self.relay_connected() {
            return Err("result_unavailable");
        }
        let current_run = cache.run.clone();
        let stream = cache
            .streams
            .get_mut(&attempt)
            .filter(|stream| stream.retained() && Some(&stream.run) == current_run.as_ref())
            .ok_or("result_unavailable")?;
        if stream.task != task || stream.browser != peer {
            return Err("ticket_invalid");
        }
        let now = web::unix_seconds().ok_or("result_unavailable")?;
        let binding = web::StreamBinding {
            task,
            attempt,
            run: &stream.run,
            target: &self.target,
            browser: peer,
        };
        let (nonce, expires) = binding.verify(&stream.key, ticket, now)?;
        stream.used.retain(|_, expires| *expires > now);
        if stream.used.contains_key(&nonce) {
            return Err("ticket_used");
        }
        if stream.used.len() >= 256 {
            return Err("result_unavailable");
        }
        stream.used.insert(nonce, expires);
        let remaining = std::time::Duration::from_secs(expires)
            .checked_sub(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| "ticket_expired")?,
            )
            .filter(|remaining| !remaining.is_zero())
            .ok_or("ticket_expired")?;
        let deadline = Instant::now() + remaining;
        Ok(StreamLease {
            task,
            attempt,
            node: stream.node.clone(),
            run: stream.run.clone(),
            expires,
            deadline: stream.finished.map_or(deadline, |finished| {
                deadline.min(finished + web::RESULT_TTL)
            }),
        })
    }

    fn check_lease(&self, lease: &StreamLease) -> Result<(), &'static str> {
        if Instant::now() >= lease.deadline
            || web::unix_seconds().is_none_or(|now| now >= lease.expires)
        {
            return Err("ticket_expired");
        }
        let cache = self.cache.lock().unwrap();
        if !cache.available
            || !self.relay_connected()
            || cache.run.as_ref() != Some(&lease.run)
            || !cache.streams.get(&lease.attempt).is_some_and(|stream| {
                stream.task == lease.task && stream.run == lease.run && stream.retained()
            })
        {
            return Err("result_unavailable");
        }
        Ok(())
    }

    pub(super) async fn write_frame(
        send: &mut iroh::endpoint::SendStream,
        bytes: &[u8],
    ) -> Result<(), ()> {
        if bytes.is_empty() || bytes.len() > web::FRAME_MAX {
            return Err(());
        }
        timeout(IO_TIMEOUT, async {
            send.write_u32(bytes.len() as u32).await.map_err(|_| ())?;
            send.write_all(bytes).await.map_err(|_| ())?;
            send.flush().await.map_err(|_| ())
        })
        .await
        .map_err(|_| ())?
    }

    async fn end_stream(
        lease: &StreamLease,
        after: u64,
        reason: &str,
        send: &mut iroh::endpoint::SendStream,
    ) -> Result<(), ()> {
        let bytes = serde_json::to_vec(&web::Response::StreamEnd {
            task_id: lease.task,
            attempt_id: lease.attempt,
            after,
            reason: reason.into(),
        })
        .map_err(|_| ())?;
        Self::write_frame(send, &bytes).await
    }

    async fn follow(
        &self,
        lease: &StreamLease,
        mut after: u64,
        send: &mut iroh::endpoint::SendStream,
    ) -> Result<(), ()> {
        let deadline = lease.deadline.min(Instant::now() + web::STREAM_FOLLOW_MAX);
        loop {
            if let Err(code) = self.check_lease(lease) {
                if code == "ticket_expired" {
                    return Self::end_stream(lease, after, "renew_required", send).await;
                }
                return Self::write_frame(send, &error(code)).await;
            }
            // A stalled local read cannot extend either the session or its ticket.
            let batch = match tokio::time::timeout_at(
                deadline.into(),
                lease
                    .node
                    .stream_batch(lease.attempt, after, lease.run.run_id),
            )
            .await
            {
                Ok(Ok(batch)) => batch,
                Ok(Err(_)) => return Self::write_frame(send, &error("result_unavailable")).await,
                Err(_) => return Self::end_stream(lease, after, "renew_required", send).await,
            };
            if Instant::now() >= deadline {
                return Self::end_stream(lease, after, "renew_required", send).await;
            }
            if let Err(code) = self.check_lease(lease) {
                if code == "ticket_expired" {
                    return Self::end_stream(lease, after, "renew_required", send).await;
                }
                return Self::write_frame(send, &error(code)).await;
            }
            let next = batch.events.last().map_or(after, |event| event.sequence);
            if !batch.events.is_empty() || !batch.finished {
                let bytes = serde_json::to_vec(&web::Response::StreamEvents {
                    task_id: lease.task,
                    attempt_id: lease.attempt,
                    events: batch.events,
                })
                .map_err(|_| ())?;
                // On backpressure at the deadline, close instead of appending a
                // new header to a possibly partially written frame. Resume from
                // the last completely decoded sequence with a fresh ticket.
                tokio::time::timeout_at(deadline.into(), Self::write_frame(send, &bytes))
                    .await
                    .map_err(|_| ())??;
                after = next;
            }
            if batch.finished {
                return Self::end_stream(lease, after, "finished", send).await;
            }
        }
    }

    pub(super) async fn read_stream(
        &self,
        request: web::StreamRead,
        peer: &str,
        send: &mut iroh::endpoint::SendStream,
    ) -> Result<(), ()> {
        let (task, attempt, ticket, after, continuous) = match request {
            web::StreamRead::Stream {
                task_id,
                attempt_id,
                ticket,
                after,
            } => (task_id, attempt_id, ticket, after, false),
            web::StreamRead::StreamFollow {
                task_id,
                attempt_id,
                ticket,
                after,
            } => (task_id, attempt_id, ticket, after, true),
        };
        let lease = match self.authorize_stream(task, attempt, &ticket, peer) {
            Ok(lease) => lease,
            Err(code) => return Self::write_frame(send, &error(code)).await,
        };
        if continuous {
            return self.follow(&lease, after, send).await;
        }
        if let Err(code) = self.check_lease(&lease) {
            return Self::write_frame(send, &error(code)).await;
        }
        let response = match lease
            .node
            .stream_events(attempt, after, lease.run.run_id)
            .await
        {
            Ok(events) => {
                if let Err(code) = self.check_lease(&lease) {
                    return Self::write_frame(send, &error(code)).await;
                }
                serde_json::to_vec(&web::Response::StreamEvents {
                    task_id: task,
                    attempt_id: attempt,
                    events,
                })
                .map_err(|_| ())?
            }
            Err(_) => error("result_unavailable"),
        };
        Self::write_frame(send, &response).await
    }
}
