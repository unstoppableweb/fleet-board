//! Daemon-local presence derived from recent requests and live streams.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use board_core::{
    Agent, AgentId, AgentName, AgentRef, AgentState, Presence, PresenceRev, PresenceState,
    Timestamp,
};
use board_protocol::sse::PresenceFrame;
use tokio::sync::broadcast;

const PRESENCE_FEED_CAPACITY: usize = 1_024;
const MINUTE_MILLIS: i64 = 60_000;
const LAPSE_GRACE: Duration = Duration::from_nanos(1);

#[derive(Debug, Clone)]
pub(crate) struct PresenceRegistry {
    window: Duration,
    inner: Arc<Mutex<PresenceInner>>,
    feed: broadcast::Sender<PresenceFrame>,
}

#[derive(Debug)]
struct PresenceInner {
    agents: HashMap<AgentId, PresenceEntry>,
    deadlines: BTreeMap<Instant, HashSet<AgentId>>,
    connected: HashSet<AgentId>,
    recent: HashSet<AgentId>,
    revision: PresenceRev,
}

#[derive(Debug, Clone)]
struct PresenceEntry {
    name: AgentName,
    state: AgentState,
    last_seen_at: Option<Timestamp>,
    last_seen_instant: Option<Instant>,
    expires_at: Option<Timestamp>,
    expires_instant: Option<Instant>,
    connections: u64,
    announced: PresenceState,
    lapse_deadline: Option<Instant>,
    deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct PresenceNow {
    wall: Timestamp,
    monotonic: Instant,
}

impl PresenceNow {
    fn now() -> Self {
        Self {
            wall: Timestamp::now(),
            monotonic: Instant::now(),
        }
    }

    fn at_wall(wall: Timestamp) -> Self {
        Self {
            wall,
            monotonic: Instant::now(),
        }
    }
}

impl PresenceRegistry {
    pub(crate) fn new(window: Duration) -> Self {
        let (feed, _) = broadcast::channel(PRESENCE_FEED_CAPACITY);
        Self {
            window,
            inner: Arc::new(Mutex::new(PresenceInner {
                agents: HashMap::new(),
                deadlines: BTreeMap::new(),
                connected: HashSet::new(),
                recent: HashSet::new(),
                revision: PresenceRev {
                    incarnation: board_core::StoreId::new().to_string(),
                    counter: 0,
                },
            })),
            feed,
        }
    }

    pub(crate) fn seed(&self, agents: impl IntoIterator<Item = Agent>) {
        self.seed_at(agents, PresenceNow::now());
    }

    fn seed_at(&self, agents: impl IntoIterator<Item = Agent>, now: PresenceNow) {
        let mut inner = self.lock();
        for agent in agents {
            if inner.agents.contains_key(&agent.id) {
                continue;
            }
            let entry = PresenceEntry::from_agent(&agent, 0, now, self.window);
            let id = agent.id;
            inner.agents.insert(id, entry);
            schedule_entry(&mut inner, id, now, self.window);
        }
    }

    pub(crate) fn update_agent(&self, agent: &Agent, now: Timestamp) {
        self.update_agent_at(agent, PresenceNow::at_wall(now));
    }

    fn update_agent_at(&self, agent: &Agent, now: PresenceNow) {
        let frames = {
            let mut inner = self.lock();
            let mut frames = advance_due(&mut inner, now, self.window);
            inner
                .agents
                .entry(agent.id)
                .or_insert_with(|| PresenceEntry::from_agent(agent, 0, now, self.window));
            if let Some(frame) = transition(&mut inner, agent.id, now, self.window) {
                frames.push(frame);
            }
            if let Some(entry) = inner.agents.get_mut(&agent.id) {
                merge_profile(entry, agent, now);
            }
            schedule_entry(&mut inner, agent.id, now, self.window);
            if let Some(frame) = transition(&mut inner, agent.id, now, self.window) {
                frames.push(frame);
            }
            frames
        };
        self.publish_all(frames);
    }

    pub(crate) fn touch_agent(
        &self,
        agent: &Agent,
        previous_seen: Option<Timestamp>,
        now: Timestamp,
    ) {
        self.touch_agent_at(agent, previous_seen, PresenceNow::at_wall(now));
    }

    fn touch_agent_at(&self, agent: &Agent, previous_seen: Option<Timestamp>, now: PresenceNow) {
        let frames = {
            let mut inner = self.lock();
            let mut frames = advance_due(&mut inner, now, self.window);
            inner.agents.entry(agent.id).or_insert_with(|| {
                let mut initial = agent.clone();
                initial.last_seen_at = previous_seen;
                PresenceEntry::from_agent(&initial, 0, now, self.window)
            });
            if let Some(frame) = transition(&mut inner, agent.id, now, self.window) {
                frames.push(frame);
            }
            if let Some(entry) = inner.agents.get_mut(&agent.id) {
                merge_profile(entry, agent, now);
                entry.last_seen_at = max_seen(entry.last_seen_at, Some(now.wall));
                entry.last_seen_instant = Some(now.monotonic);
            }
            schedule_entry(&mut inner, agent.id, now, self.window);
            if let Some(frame) = transition(&mut inner, agent.id, now, self.window) {
                frames.push(frame);
            }
            frames
        };
        self.publish_all(frames);
    }

    pub(crate) fn stream(
        &self,
        agent: &Agent,
        now: Timestamp,
    ) -> (PresenceStreamGuard, broadcast::Receiver<PresenceFrame>) {
        self.stream_at(agent, PresenceNow::at_wall(now))
    }

    fn stream_at(
        &self,
        agent: &Agent,
        now: PresenceNow,
    ) -> (PresenceStreamGuard, broadcast::Receiver<PresenceFrame>) {
        let receiver = self.feed.subscribe();
        let frames = {
            let mut inner = self.lock();
            let mut frames = advance_due(&mut inner, now, self.window);
            if let std::collections::hash_map::Entry::Vacant(slot) = inner.agents.entry(agent.id) {
                slot.insert(PresenceEntry::from_agent(agent, 0, now, self.window));
                schedule_entry(&mut inner, agent.id, now, self.window);
            }
            if let Some(frame) = transition(&mut inner, agent.id, now, self.window) {
                frames.push(frame);
            }
            if let Some(entry) = inner.agents.get_mut(&agent.id) {
                merge_profile(entry, agent, now);
                entry.connections = entry.connections.saturating_add(1);
            }
            schedule_entry(&mut inner, agent.id, now, self.window);
            if let Some(frame) = transition(&mut inner, agent.id, now, self.window) {
                frames.push(frame);
            }
            frames
        };
        self.publish_all(frames);
        (
            PresenceStreamGuard {
                registry: self.clone(),
                agent: agent.id,
            },
            receiver,
        )
    }

    pub(crate) fn get(&self, agent: AgentId, now: Timestamp) -> Option<Presence> {
        self.get_at(agent, PresenceNow::at_wall(now))
    }

    fn get_at(&self, agent: AgentId, now: PresenceNow) -> Option<Presence> {
        let (current, frames) = {
            let mut inner = self.lock();
            let mut frames = advance_due(&mut inner, now, self.window);
            let current = inner
                .agents
                .get(&agent)
                .map(|entry| presence(entry, now, self.window));
            if let Some(frame) = transition(&mut inner, agent, now, self.window) {
                frames.push(frame);
            }
            (current, frames)
        };
        self.publish_all(frames);
        current
    }

    pub(crate) fn snapshot(
        &self,
        agents: &[AgentId],
        now: Timestamp,
    ) -> (Vec<(AgentId, Presence)>, PresenceRev) {
        self.snapshot_at(agents, PresenceNow::at_wall(now))
    }

    fn snapshot_at(
        &self,
        agents: &[AgentId],
        now: PresenceNow,
    ) -> (Vec<(AgentId, Presence)>, PresenceRev) {
        let (items, frames, revision) = {
            let mut inner = self.lock();
            let mut frames = advance_due(&mut inner, now, self.window);
            let mut items = Vec::with_capacity(agents.len());
            for agent in agents {
                if let Some(frame) = transition(&mut inner, *agent, now, self.window) {
                    frames.push(frame);
                }
                if let Some(entry) = inner.agents.get(agent) {
                    items.push((*agent, presence(entry, now, self.window)));
                }
            }
            (items, frames, inner.revision.clone())
        };
        self.publish_all(frames);
        (items, revision)
    }

    pub(crate) fn revision(&self) -> PresenceRev {
        self.lock().revision.clone()
    }

    pub(crate) fn query_sets(&self, now: Timestamp) -> (Vec<AgentId>, Vec<AgentId>) {
        let clock = PresenceNow::at_wall(now);
        let (mut connected, mut recent, frames) = {
            let mut inner = self.lock();
            let frames = advance_due(&mut inner, clock, self.window);
            (
                inner
                    .connected
                    .iter()
                    .filter(|id| {
                        inner.agents.get(id).is_some_and(|entry| {
                            entry.expires_at.is_none_or(|expiry| expiry > clock.wall)
                        })
                    })
                    .copied()
                    .collect::<Vec<_>>(),
                inner
                    .recent
                    .iter()
                    .filter(|id| {
                        inner.agents.get(id).is_some_and(|entry| {
                            entry.expires_at.is_none_or(|expiry| expiry > clock.wall)
                        })
                    })
                    .copied()
                    .collect::<Vec<_>>(),
                frames,
            )
        };
        connected.sort_unstable();
        recent.sort_unstable();
        self.publish_all(frames);
        (connected, recent)
    }

    #[cfg(test)]
    fn connected_agents(&self) -> Vec<AgentId> {
        let mut ids: Vec<_> = self.lock().connected.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub(crate) fn sweep(&self, now: Timestamp) {
        self.sweep_at(PresenceNow::at_wall(now));
    }

    fn sweep_at(&self, now: PresenceNow) {
        let frames = {
            let mut inner = self.lock();
            advance_due(&mut inner, now, self.window)
        };
        self.publish_all(frames);
    }

    fn disconnect(&self, agent: AgentId) {
        self.disconnect_at(agent, PresenceNow::now());
    }

    fn disconnect_at(&self, agent: AgentId, now: PresenceNow) {
        let frames = {
            let mut inner = self.lock();
            let mut frames = advance_due(&mut inner, now, self.window);
            if inner.agents.contains_key(&agent) {
                if let Some(frame) = transition(&mut inner, agent, now, self.window) {
                    frames.push(frame);
                }
                if let Some(entry) = inner.agents.get_mut(&agent) {
                    entry.connections = entry.connections.saturating_sub(1);
                }
                schedule_entry(&mut inner, agent, now, self.window);
                if let Some(frame) = transition(&mut inner, agent, now, self.window) {
                    frames.push(frame);
                }
            }
            frames
        };
        self.publish_all(frames);
    }

    fn publish_all(&self, frames: impl IntoIterator<Item = PresenceFrame>) {
        for frame in frames {
            let _ = self.feed.send(frame);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PresenceInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Releases one authenticated stream count exactly once when the stream ends.
#[derive(Debug)]
pub struct PresenceStreamGuard {
    registry: PresenceRegistry,
    agent: AgentId,
}

impl Drop for PresenceStreamGuard {
    fn drop(&mut self) {
        self.registry.disconnect(self.agent);
    }
}

impl PresenceEntry {
    fn from_agent(agent: &Agent, connections: u64, now: PresenceNow, window: Duration) -> Self {
        let mut entry = Self {
            name: agent.name.clone(),
            state: agent.state,
            last_seen_at: agent.last_seen_at,
            last_seen_instant: agent
                .last_seen_at
                .and_then(|seen| instant_for_timestamp(seen, now)),
            expires_at: agent.expires_at,
            expires_instant: agent
                .expires_at
                .and_then(|expires_at| deadline_for_timestamp(expires_at, now)),
            connections,
            announced: PresenceState::Inactive,
            lapse_deadline: None,
            deadline: None,
        };
        entry.announced = presence(&entry, now, window).state;
        entry
    }
}

/// The single presence derivation used for snapshots, frames and lapse sweeps.
fn presence(agent: &PresenceEntry, now: PresenceNow, window: Duration) -> Presence {
    let state = if agent
        .expires_at
        .is_some_and(|expires_at| expires_at <= now.wall)
    {
        PresenceState::Expired
    } else if agent.state == AgentState::Disabled {
        PresenceState::Disabled
    } else if agent.connections > 0
        || agent
            .last_seen_instant
            .is_some_and(|seen| now.monotonic.saturating_duration_since(seen) <= window)
    {
        PresenceState::Active
    } else {
        PresenceState::Inactive
    };
    Presence {
        state,
        last_seen_at: agent.last_seen_at.map(round_to_minute),
    }
}

fn transition(
    inner: &mut PresenceInner,
    id: AgentId,
    now: PresenceNow,
    window: Duration,
) -> Option<PresenceFrame> {
    let entry = inner.agents.get(&id)?;
    let before = entry.announced;
    let after = presence(entry, now, window).state;
    if before == after {
        return None;
    }
    inner.agents.get_mut(&id)?.announced = after;
    inner.revision.counter = inner.revision.counter.saturating_add(1);
    let revision = inner.revision.clone();
    let entry = inner.agents.get(&id)?;
    Some(PresenceFrame {
        agent: AgentRef {
            id,
            name: entry.name.clone(),
            presence: None,
        },
        presence: presence(entry, now, window),
        presence_rev: revision,
    })
}

fn schedule_entry(inner: &mut PresenceInner, id: AgentId, now: PresenceNow, window: Duration) {
    let Some(entry) = inner.agents.get_mut(&id) else {
        return;
    };
    let previous = entry.deadline;
    let expired = entry
        .expires_at
        .is_some_and(|expires_at| expires_at <= now.wall);
    entry.lapse_deadline =
        if entry.connections == 0 && entry.state != AgentState::Disabled && !expired {
            entry
                .last_seen_instant
                .and_then(|seen| seen.checked_add(window.saturating_add(LAPSE_GRACE)))
                .filter(|at| *at > now.monotonic)
        } else {
            None
        };
    let expiry = entry.expires_instant.filter(|expires_at| {
        *expires_at > now.monotonic && entry.expires_at.is_none_or(|at| at > now.wall)
    });
    let next = match (entry.lapse_deadline, expiry) {
        (Some(lapse), Some(expiry)) => Some(lapse.min(expiry)),
        (Some(lapse), None) => Some(lapse),
        (None, Some(expiry)) => Some(expiry),
        (None, None) => None,
    };
    entry.deadline = next;
    if let Some(previous) = previous
        && let Some(ids) = inner.deadlines.get_mut(&previous)
    {
        ids.remove(&id);
        if ids.is_empty() {
            inner.deadlines.remove(&previous);
        }
    }
    if let Some(next) = next {
        inner.deadlines.entry(next).or_default().insert(id);
    }
    sync_query_sets(inner, id, now);
}

fn sync_query_sets(inner: &mut PresenceInner, id: AgentId, now: PresenceNow) {
    let Some(entry) = inner.agents.get(&id) else {
        return;
    };
    let expired = entry
        .expires_at
        .is_some_and(|expires_at| expires_at <= now.wall);
    if entry.connections > 0 && !expired {
        inner.connected.insert(id);
    } else {
        inner.connected.remove(&id);
    }
    if entry.state != AgentState::Disabled
        && !expired
        && entry
            .lapse_deadline
            .is_some_and(|deadline| deadline > now.monotonic)
    {
        inner.recent.insert(id);
    } else {
        inner.recent.remove(&id);
    }
}

fn advance_due(
    inner: &mut PresenceInner,
    now: PresenceNow,
    window: Duration,
) -> Vec<PresenceFrame> {
    let mut frames = Vec::new();
    while let Some((&at, _)) = inner.deadlines.first_key_value() {
        if at > now.monotonic {
            break;
        }
        let Some((at, ids)) = inner.deadlines.pop_first() else {
            break;
        };
        for id in ids {
            if inner
                .agents
                .get(&id)
                .is_none_or(|entry| entry.deadline != Some(at))
            {
                continue;
            }
            if let Some(entry) = inner.agents.get_mut(&id) {
                entry.deadline = None;
                if entry
                    .lapse_deadline
                    .is_some_and(|deadline| deadline <= now.monotonic)
                {
                    entry.lapse_deadline = None;
                }
                if entry
                    .expires_instant
                    .is_some_and(|deadline| deadline <= now.monotonic)
                    && entry
                        .expires_at
                        .is_some_and(|expires_at| expires_at > now.wall)
                {
                    entry.expires_instant = entry
                        .expires_at
                        .and_then(|expires_at| deadline_for_timestamp(expires_at, now));
                }
            }
            schedule_entry(inner, id, now, window);
            if let Some(frame) = transition(inner, id, now, window) {
                frames.push(frame);
            }
        }
    }
    frames
}

fn merge_profile(entry: &mut PresenceEntry, agent: &Agent, now: PresenceNow) {
    entry.name.clone_from(&agent.name);
    if entry.state != AgentState::Disabled {
        entry.state = agent.state;
    }
    if let Some(incoming_seen) = agent.last_seen_at
        && entry
            .last_seen_at
            .is_none_or(|current| incoming_seen > current)
    {
        entry.last_seen_at = Some(incoming_seen);
        entry.last_seen_instant = instant_for_timestamp(incoming_seen, now);
    }
    let expiry = match (entry.expires_at, agent.expires_at) {
        (Some(current), Some(incoming)) => Some(current.min(incoming)),
        (Some(current), None) => Some(current),
        (None, incoming) => incoming,
    };
    if expiry != entry.expires_at {
        entry.expires_at = expiry;
        entry.expires_instant = expiry.and_then(|at| deadline_for_timestamp(at, now));
    }
}

fn instant_for_timestamp(timestamp: Timestamp, now: PresenceNow) -> Option<Instant> {
    if timestamp >= now.wall {
        return Some(now.monotonic);
    }
    let millis = u64::try_from(now.wall.0.saturating_sub(timestamp.0)).ok()?;
    now.monotonic.checked_sub(Duration::from_millis(millis))
}

fn deadline_for_timestamp(timestamp: Timestamp, now: PresenceNow) -> Option<Instant> {
    if timestamp <= now.wall {
        return Some(now.monotonic);
    }
    let millis = u64::try_from(timestamp.0.saturating_sub(now.wall.0)).ok()?;
    now.monotonic.checked_add(Duration::from_millis(millis))
}

fn max_seen(left: Option<Timestamp>, right: Option<Timestamp>) -> Option<Timestamp> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    }
}

fn round_to_minute(timestamp: Timestamp) -> Timestamp {
    Timestamp(timestamp.0.div_euclid(MINUTE_MILLIS) * MINUTE_MILLIS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    };

    fn agent(name: &str, state: AgentState, last_seen_at: Option<Timestamp>) -> Agent {
        Agent {
            id: AgentId::new(),
            parent: None,
            expires_at: None,
            name: AgentName::parse(name).unwrap(),
            kind: board_core::AgentKind::Agent,
            display_name: None,
            harness: None,
            harness_ref: None,
            state,
            created_at: Timestamp(0),
            last_seen_at,
            delivery_channels: Vec::new(),
            delivery: None,
            delivery_prefs: board_core::DeliveryPrefs::default(),
        }
    }

    fn clock(wall: i64) -> PresenceNow {
        PresenceNow {
            wall: Timestamp(wall),
            monotonic: Instant::now(),
        }
    }

    fn advance(now: PresenceNow, elapsed: Duration) -> PresenceNow {
        let millis = i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
        PresenceNow {
            wall: Timestamp(now.wall.0.saturating_add(millis)),
            monotonic: now.monotonic + elapsed,
        }
    }

    #[test]
    fn presence_flips_at_window_lapse_and_disable_overrides_open_streams() {
        let window = Duration::from_secs(60);
        let now = clock(1_800_000_000_000);
        let recently_seen = agent("recently-seen", AgentState::Active, Some(now.wall));
        let registry = PresenceRegistry::new(window);
        let mut frames = registry.feed.subscribe();
        registry.seed_at([recently_seen.clone()], now);
        assert_eq!(
            registry.get_at(recently_seen.id, now).map(|p| p.state),
            Some(PresenceState::Active)
        );

        let after_window = advance(now, Duration::from_millis(60_001));
        registry.sweep_at(after_window);
        assert_eq!(
            registry
                .get_at(recently_seen.id, after_window)
                .map(|p| p.state),
            Some(PresenceState::Inactive)
        );
        let lapsed = frames.try_recv().unwrap();
        assert_eq!(lapsed.agent.id, recently_seen.id);
        assert_eq!(lapsed.presence.state, PresenceState::Inactive);
        assert_eq!(lapsed.presence_rev.counter, 1);

        let open_agent = agent("open-stream", AgentState::Active, None);
        registry.seed_at([open_agent.clone()], after_window);
        let (guard, _stream_receiver) = registry.stream_at(&open_agent, after_window);
        let much_later = advance(after_window, Duration::from_secs(1_000));
        assert_eq!(
            registry.get_at(open_agent.id, much_later).map(|p| p.state),
            Some(PresenceState::Active),
            "an open authenticated stream keeps the agent active beyond its last-seen window"
        );
        let opened = frames.try_recv().unwrap();
        assert_eq!(opened.agent.id, open_agent.id);
        assert_eq!(opened.presence.state, PresenceState::Active);

        let mut disabled = open_agent.clone();
        disabled.state = AgentState::Disabled;
        registry.update_agent_at(&disabled, much_later);
        let disabled_frame = frames.try_recv().unwrap();
        assert_eq!(disabled_frame.agent.id, open_agent.id);
        assert_eq!(disabled_frame.presence.state, PresenceState::Disabled);
        registry.disconnect_at(open_agent.id, much_later);
        std::mem::forget(guard);
        assert_eq!(
            registry.get_at(open_agent.id, much_later).map(|p| p.state),
            Some(PresenceState::Disabled)
        );
    }

    #[test]
    fn presence_lapse_uses_monotonic_time_across_wall_clock_changes() {
        let window = Duration::from_secs(60);
        let start = clock(1_800_000_000_000);
        let seen = agent("monotonic-lapse", AgentState::Active, Some(start.wall));
        let registry = PresenceRegistry::new(window);
        registry.seed_at([seen.clone()], start);

        let wall_moved_back = PresenceNow {
            wall: Timestamp(start.wall.0.saturating_sub(86_400_000)),
            monotonic: start.monotonic + Duration::from_secs(30),
        };
        assert_eq!(
            registry
                .get_at(seen.id, wall_moved_back)
                .map(|value| value.state),
            Some(PresenceState::Active)
        );

        let wall_moved_forward = PresenceNow {
            wall: Timestamp(start.wall.0.saturating_add(86_400_000)),
            monotonic: start.monotonic + Duration::from_secs(59),
        };
        assert_eq!(
            registry
                .get_at(seen.id, wall_moved_forward)
                .map(|value| value.state),
            Some(PresenceState::Active)
        );

        let lapsed = PresenceNow {
            wall: Timestamp(start.wall.0.saturating_sub(172_800_000)),
            monotonic: start.monotonic + window + LAPSE_GRACE,
        };
        registry.sweep_at(lapsed);
        assert_eq!(
            registry.get_at(seen.id, lapsed).map(|value| value.state),
            Some(PresenceState::Inactive)
        );
    }

    #[test]
    fn presence_snapshot_keeps_values_and_revision_together() {
        let now = clock(1_800_000_000_000);
        let active = agent("snapshot", AgentState::Active, Some(now.wall));
        let agent_id = active.id;
        let registry = PresenceRegistry::new(Duration::from_secs(60));
        registry.seed_at([active.clone()], now);

        let (before, before_rev) = registry.snapshot_at(&[agent_id], now);
        assert_eq!(before[0].1.state, PresenceState::Active);
        let active_counter = before_rev.counter;
        let disabled_counter = active_counter.saturating_add(1);
        let changed = advance(now, Duration::from_millis(1));

        let mut disabled = active.clone();
        disabled.state = AgentState::Disabled;
        let start = Arc::new(Barrier::new(3));
        let disabled_seen = Arc::new(AtomicBool::new(false));
        let reader_registry = registry.clone();
        let reader_start = Arc::clone(&start);
        let reader_disabled_seen = Arc::clone(&disabled_seen);
        let reader = std::thread::spawn(move || {
            reader_start.wait();
            for _ in 0..1_000 {
                let (items, revision) = reader_registry.snapshot_at(&[agent_id], changed);
                assert!(
                    (items[0].1.state == PresenceState::Active
                        && revision.counter == active_counter)
                        || (items[0].1.state == PresenceState::Disabled
                            && revision.counter == disabled_counter)
                );
                if reader_disabled_seen.load(Ordering::Acquire) {
                    break;
                }
            }
        });
        let writer_registry = registry.clone();
        let writer_start = Arc::clone(&start);
        let writer_disabled_seen = Arc::clone(&disabled_seen);
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            writer_registry.update_agent_at(&disabled, changed);
            writer_disabled_seen.store(true, Ordering::Release);
        });
        start.wait();
        reader.join().unwrap();
        writer.join().unwrap();

        let (after, after_rev) = registry.snapshot_at(&[agent_id], changed);
        assert_eq!(after[0].1.state, PresenceState::Disabled);
        assert_eq!(after_rev.counter, disabled_counter);
    }

    #[test]
    fn a_stream_closing_at_the_lapse_boundary_still_announces_the_lapse() {
        let window = Duration::from_secs(60);
        let start = clock(1_800_000_000_000);
        let seen = agent("boundary", AgentState::Active, Some(start.wall));
        let registry = PresenceRegistry::new(window);
        registry.seed_at([seen.clone()], start);
        let (guard, _receiver) = registry.stream_at(&seen, start);
        let mut frames = registry.feed.subscribe();

        let boundary = advance(start, window);
        registry.sweep_at(boundary);
        registry.disconnect_at(seen.id, boundary);
        std::mem::forget(guard);
        assert_eq!(
            registry.get_at(seen.id, boundary).map(|p| p.state),
            Some(PresenceState::Active)
        );
        let after_boundary = PresenceNow {
            wall: Timestamp(boundary.wall.0.saturating_add(1)),
            monotonic: boundary.monotonic + LAPSE_GRACE,
        };
        registry.sweep_at(after_boundary);
        let lapsed = frames.try_recv().expect("the lapse is announced");
        assert_eq!(lapsed.agent.id, seen.id);
        assert_eq!(lapsed.presence.state, PresenceState::Inactive);
    }

    #[test]
    fn expired_agents_override_disabled_and_connected_presence() {
        let window = Duration::from_secs(60);
        let now = clock(1_800_000_000_000);
        let expires_at = Timestamp(now.wall.0.saturating_add(5_000));
        let mut delegate = agent("expiring-connected", AgentState::Active, None);
        delegate.expires_at = Some(expires_at);
        let registry = PresenceRegistry::new(window);
        registry.seed_at([delegate.clone()], now);
        let mut frames = registry.feed.subscribe();
        let (guard, _stream_receiver) = registry.stream_at(&delegate, now);
        assert_eq!(
            frames.try_recv().unwrap().presence.state,
            PresenceState::Active
        );

        let before_expiry = advance(now, Duration::from_millis(4_999));
        let mut disabled = delegate.clone();
        disabled.state = AgentState::Disabled;
        registry.update_agent_at(&disabled, before_expiry);
        assert_eq!(
            frames.try_recv().unwrap().presence.state,
            PresenceState::Disabled
        );

        let at_expiry = advance(now, Duration::from_millis(5_000));
        registry.sweep_at(at_expiry);
        let expired = frames.try_recv().unwrap();
        assert_eq!(expired.agent.id, delegate.id);
        assert_eq!(expired.presence.state, PresenceState::Expired);

        registry.update_agent_at(&disabled, at_expiry);
        registry.disconnect_at(delegate.id, at_expiry);
        assert_eq!(
            registry
                .get_at(delegate.id, at_expiry)
                .map(|value| value.state),
            Some(PresenceState::Expired)
        );
        assert!(matches!(
            frames.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        std::mem::forget(guard);
    }

    #[test]
    fn expiry_deadline_emits_without_a_request() {
        let now = clock(1_800_000_000_000);
        let expires_at = Timestamp(now.wall.0.saturating_add(5_000));
        let mut delegate = agent("expiry-deadline", AgentState::Active, None);
        delegate.expires_at = Some(expires_at);
        let registry = PresenceRegistry::new(Duration::from_secs(60));
        let mut frames = registry.feed.subscribe();
        registry.seed_at([delegate.clone()], now);

        registry.sweep_at(advance(now, Duration::from_millis(5_000)));

        let expired = frames.try_recv().unwrap();
        assert_eq!(expired.agent.id, delegate.id);
        assert_eq!(expired.presence.state, PresenceState::Expired);
    }

    #[test]
    fn overlapping_stream_guards_follow_the_aggregate_connection_count() {
        let registry = PresenceRegistry::new(Duration::from_secs(60));
        let now = PresenceNow::now();
        let agent = agent("overlapping", AgentState::Active, None);
        registry.seed_at([agent.clone()], now);
        let mut frames = registry.feed.subscribe();
        let start = Arc::new(Barrier::new(3));
        let connected = Arc::new(Barrier::new(3));
        let release = Arc::new(Barrier::new(3));
        let threads = (0..2)
            .map(|_| {
                let registry = registry.clone();
                let agent = agent.clone();
                let start = Arc::clone(&start);
                let connected = Arc::clone(&connected);
                let release = Arc::clone(&release);
                std::thread::spawn(move || {
                    start.wait();
                    let (guard, _receiver) = registry.stream_at(&agent, PresenceNow::now());
                    connected.wait();
                    release.wait();
                    drop(guard);
                })
            })
            .collect::<Vec<_>>();

        start.wait();
        connected.wait();
        assert_eq!(registry.connected_agents(), vec![agent.id]);
        let mut disabled = agent.clone();
        disabled.state = AgentState::Disabled;
        let changed = PresenceNow::now();
        registry.update_agent_at(&disabled, changed);
        registry.update_agent_at(&agent, changed);
        release.wait();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(registry.connected_agents(), Vec::<AgentId>::new());
        assert_eq!(
            frames.try_recv().unwrap().presence.state,
            PresenceState::Active
        );
        assert_eq!(
            frames.try_recv().unwrap().presence.state,
            PresenceState::Disabled
        );
        assert!(matches!(
            frames.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}
