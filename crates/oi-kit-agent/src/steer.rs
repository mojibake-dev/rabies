//! Adds queued user guidance when the agent is between model and tool turns.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_provider_types::conversation::message::Message;
use oi_kit_provider_types::conversation::{Conversation, EffectiveRole};
use oi_kit_provider_types::maybe_send::{MaybeSend, MaybeSync};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::operation::{
    applied, ends_turn, last_effective_role, messages_since_kickoff, not_applicable, Emitter,
    Operation, OperationResult,
};

pub type SteerQueue = Arc<Mutex<VecDeque<Message>>>;

/// The cancellation the run's tool calls hold: the run's own, or a firing. Firing it
/// stops the calls in flight while the run goes on, so a message the user sends now
/// reaches the model in the same turn: a shell command comes back with what it printed
/// so far, and the turn continues with the message. A call holds a child of the current
/// generation, and a call that starts after a firing holds the next one, so later calls
/// run whole.
#[derive(Clone)]
pub struct InterruptGate {
    run: CancellationToken,
    current: Arc<std::sync::Mutex<CancellationToken>>,
}

impl InterruptGate {
    /// The gate of one run, whose token is `run`.
    pub fn new(run: CancellationToken) -> Self {
        let current = run.child_token();
        Self {
            run,
            current: Arc::new(std::sync::Mutex::new(current)),
        }
    }

    /// What a tool call holds until it returns.
    pub fn token(&self) -> CancellationToken {
        self.current
            .lock()
            .expect("interrupt gate poisoned")
            .child_token()
    }

    /// Stops the calls holding the current token, and arms the next one.
    pub fn fire(&self) {
        std::mem::replace(
            &mut *self.current.lock().expect("interrupt gate poisoned"),
            self.run.child_token(),
        )
        .cancel();
    }
}

pub struct SteerOperation {
    queue: SteerQueue,
    drained: std::sync::Mutex<Vec<Message>>,
}

impl SteerOperation {
    pub fn new(queue: SteerQueue) -> Self {
        Self {
            queue,
            drained: std::sync::Mutex::default(),
        }
    }

    fn take_drained<E>(&self) -> Vec<E>
    where
        E: From<Message>,
    {
        std::mem::take(&mut *self.drained.lock().unwrap())
            .into_iter()
            .map(E::from)
            .collect()
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl<S, E> Operation<S, E> for SteerOperation
where
    S: MaybeSend + MaybeSync + 'static,
    E: From<Message> + MaybeSend + 'static,
{
    fn name(&self) -> &'static str {
        "steer"
    }

    async fn finalize_cancellation(
        &self,
        _session: &S,
        _conversation: &Conversation,
        _emit: &Emitter,
    ) -> Vec<E> {
        self.take_drained()
    }

    async fn run(
        &self,
        _session: &S,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<E>> {
        let messages = messages_since_kickoff(conversation)?;
        let between_turns =
            ends_turn(messages) || last_effective_role(messages)? == EffectiveRole::Tool;
        if !between_turns {
            return not_applicable();
        }

        let pending: Vec<_> = self
            .queue
            .lock()
            .await
            .drain(..)
            .map(Message::with_steer)
            .collect();
        if pending.is_empty() {
            return not_applicable();
        }

        let mut drained = Vec::with_capacity(pending.len());
        for message in pending {
            drained.push(emit.message(message));
        }
        *self.drained.lock().unwrap() = drained;
        applied(self.take_drained())
    }
}

#[cfg(test)]
mod tests {
    use super::InterruptGate;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn a_fired_gate_stops_the_calls_holding_its_token_and_arms_the_next() {
        let run = CancellationToken::new();
        let gate = InterruptGate::new(run.clone());
        let first = gate.token();
        let second = gate.token();
        gate.fire();
        assert!(first.is_cancelled() && second.is_cancelled());
        let later = gate.token();
        assert!(!later.is_cancelled());
        gate.fire();
        assert!(later.is_cancelled());

        let gate = InterruptGate::new(run.clone());
        let held = gate.token();
        run.cancel();
        assert!(
            held.is_cancelled(),
            "the run's own cancellation still stops its calls"
        );
    }
}
