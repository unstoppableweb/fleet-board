//! Bounded sliding-window admission, without retaining message content.
use board_core::AgentId;
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(60);
const CAPACITY: usize = 16_384;

#[derive(Debug, Default)]
pub(crate) struct MessageRate {
    sends: VecDeque<Send>,
    senders: HashMap<AgentId, u32>,
    pairs: HashMap<(AgentId, AgentId), u32>,
}
#[derive(Debug)]
struct Send {
    at: Instant,
    sender: AgentId,
    recipients: Vec<AgentId>,
}
impl MessageRate {
    pub(crate) fn admit(&mut self, sender: AgentId, recipients: &[AgentId], now: Instant) -> bool {
        while self
            .sends
            .front()
            .is_some_and(|send| now.duration_since(send.at) >= WINDOW)
        {
            let Some(send) = self.sends.pop_front() else {
                break;
            };
            decrement(&mut self.senders, &send.sender);
            for recipient in send.recipients {
                decrement(&mut self.pairs, &(send.sender, recipient));
            }
        }
        let new_pairs = recipients
            .iter()
            .filter(|&&recipient| !self.pairs.contains_key(&(sender, recipient)))
            .count();
        if self.sends.len() >= CAPACITY
            || self.pairs.len().saturating_add(new_pairs) > CAPACITY
            || self.senders.get(&sender).copied().unwrap_or(0) >= 60
            || recipients
                .iter()
                .any(|&recipient| self.pairs.get(&(sender, recipient)).copied().unwrap_or(0) >= 10)
        {
            return false;
        }
        *self.senders.entry(sender).or_default() += 1;
        for &recipient in recipients {
            *self.pairs.entry((sender, recipient)).or_default() += 1;
        }
        self.sends.push_back(Send {
            at: now,
            sender,
            recipients: recipients.to_vec(),
        });
        true
    }
}
fn decrement<K: std::hash::Hash + Eq>(counts: &mut HashMap<K, u32>, key: &K) {
    if let Some(count) = counts.get_mut(key) {
        *count -= 1;
        if *count == 0 {
            counts.remove(key);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sender_and_pair_limits_slide_without_cross_sender_interference() {
        let mut limits = MessageRate::default();
        let sender = AgentId::new();
        let recipient = AgentId::new();
        let now = Instant::now();
        for _ in 0..10 {
            assert!(limits.admit(sender, &[recipient], now));
        }
        assert!(!limits.admit(sender, &[recipient], now));
        assert!(limits.admit(AgentId::new(), &[recipient], now));
        for _ in 10..60 {
            assert!(limits.admit(sender, &[AgentId::new()], now));
        }
        assert!(!limits.admit(sender, &[AgentId::new()], now));
        assert!(limits.admit(sender, &[recipient], now + WINDOW));
    }
    #[test]
    fn fanout_is_admitted_as_one_sender_request() {
        let mut limits = MessageRate::default();
        let sender = AgentId::new();
        let recipients = (0..100).map(|_| AgentId::new()).collect::<Vec<_>>();
        let now = Instant::now();
        for _ in 0..10 {
            assert!(limits.admit(sender, &recipients, now));
        }
        assert!(!limits.admit(sender, &recipients, now));
        assert_eq!(limits.senders[&sender], 10);
    }
}
