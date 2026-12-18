//! `sticky-weighted` per-session account pins (Claude group).
//!
//! A session (`X-Llmux-Session`, else the Claude `metadata.user_id` session)
//! is assigned an account on its FIRST request and keeps it: a move rewrites
//! the whole session context into the new account's prompt cache at
//! cache-write prices. A pinned session moves only on a
//! [`select::HardLimit`], never back to an account it left while any other
//! account can serve, and every move is counted as a hop.
//!
//! Decisions are pure ([`decide`]); this module's impure half is the store:
//! the in-memory map behind ONE mutex (so two parallel first requests of one
//! session resolve to the same account — the decision and its record happen
//! under the same lock), and a writer thread that persists the latest
//! snapshot to `session-pins.json` (0600, atomic rename) beside the other
//! daemon state. The file holds only hashed session keys, account ids and
//! timestamps — no credential, prompt or raw session id.
//!
//! Fail-safe: a missing file starts empty; an unreadable or corrupt file is
//! logged, moved aside when possible, and the store starts empty (new
//! requests then get the priority-drain pick, exactly the rollback mode's
//! target). A write failure is logged and never fails a request.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::select::{self, HardLimit, RequestScope, SelectParams};
use super::{AccountId, PoolSnapshot};
use crate::routing::BackendGroup;

/// Pin-file schema version.
const FILE_VERSION: u32 = 1;
/// Refuse to read a pin file larger than this (a pathological file must not
/// stall startup); the store then starts empty, as for a corrupt file.
const FILE_LIMIT: u64 = 16 * 1024 * 1024;
/// Hard cap on stored pins, newest `last_ms` kept, independent of idle age.
const MAX_PINS: usize = 50_000;
/// Hop receipts kept for the per-day metric.
const HOP_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);
/// `last_ms` is refreshed in memory on every request but only re-persisted
/// when it moved by at least this much (keeps idle pruning honest without a
/// file write per request).
const TOUCH_PERSIST: Duration = Duration::from_secs(3600);
/// A pin counts as "active" in status when used within this window.
pub const ACTIVE_WINDOW: Duration = Duration::from_secs(3600);

/// One session's pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPin {
    /// Account id the session is pinned to.
    pub account: String,
    /// Accounts this session was moved OFF (never re-entered while any other
    /// account can serve).
    #[serde(default)]
    pub left: Vec<String>,
    pub first_ms: u64,
    pub last_ms: u64,
    #[serde(default)]
    pub moves: u32,
}

/// One forced move of a live session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hop {
    pub at_ms: u64,
    pub from: String,
    pub to: String,
    pub reason: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct PinFile {
    v: u32,
    #[serde(default)]
    pins: BTreeMap<String, SessionPin>,
    #[serde(default)]
    hops: Vec<Hop>,
}

/// What [`decide`] concluded for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Existing pin holds.
    Keep(AccountId),
    /// First request of the session: assign.
    Assign(AccountId),
    /// The pinned account hit a hard limit: move once, re-pin.
    Move {
        from: AccountId,
        to: AccountId,
        reason: HardLimit,
    },
    /// The pinned account holds a SHORT or heuristic park (not a hard
    /// limit): the pin stays, and this request takes the normal lease path
    /// until the park lapses. Counted as a detour, not a hop.
    Detour(AccountId),
    /// No account in the group can serve (every one hard-limited). The caller
    /// falls back to the normal (priority-drain) lease path, which answers
    /// with its usual exhaustion semantics.
    Unserved,
}

/// Pure per-request decision for a session given its current pin.
pub fn decide(
    pin: Option<&SessionPin>,
    snapshot: &PoolSnapshot,
    params: &SelectParams,
    group: Option<BackendGroup>,
    now: SystemTime,
    scope: RequestScope,
) -> Decision {
    let Some(pin) = pin else {
        return match select::pick_session_account(snapshot, params, group, now, scope, &[]) {
            Some(id) => Decision::Assign(id),
            None => Decision::Unserved,
        };
    };
    let pinned = AccountId(pin.account.clone());
    let Some(reason) = select::hard_limit(snapshot, params, group, &pinned, now, scope) else {
        let parked = snapshot
            .accounts
            .iter()
            .find(|a| a.id == pinned)
            .is_some_and(|a| select::soft_parked(a, now, scope));
        return if parked {
            Decision::Detour(pinned)
        } else {
            Decision::Keep(pinned)
        };
    };
    let mut left: Vec<AccountId> = pin.left.iter().map(|a| AccountId(a.clone())).collect();
    left.push(pinned.clone());
    match select::pick_session_account(snapshot, params, group, now, scope, &left) {
        Some(to) if to != pinned => Decision::Move {
            from: pinned,
            to,
            reason,
        },
        _ => Decision::Unserved,
    }
}

/// The stable pin key of a request: the operator session name when present,
/// else the Claude Code session parsed from `metadata.user_id`, scoped by the
/// auth-gate tenant. Hashed, so the
/// pin file never stores a raw session id. `None` = unkeyed request (served
/// by the normal priority-drain path, never pinned).
pub fn session_key(
    tenant: Option<&str>,
    session_name: Option<&str>,
    user_id: Option<&str>,
) -> Option<String> {
    let session = match (session_name, user_id) {
        (Some(name), _) if !name.is_empty() => format!("name:{name}"),
        (_, Some(user_id)) => {
            format!(
                "sid:{}",
                crate::proxy::auto_classifier::session_identity(user_id)?
            )
        }
        _ => return None,
    };
    // Tenant-scoped: two client keys reusing one session name never share a pin.
    let raw = format!("{}\u{1f}{session}", tenant.unwrap_or(""));
    let digest = Sha256::digest(raw.as_bytes());
    Some(digest[..16].iter().map(|b| format!("{b:02x}")).collect())
}

/// Status view of the store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinStats {
    /// Pins per account (all stored pins).
    pub pinned: BTreeMap<String, usize>,
    /// Pins per account used within [`ACTIVE_WINDOW`].
    pub active: BTreeMap<String, usize>,
    /// Hops in the last 24 hours.
    pub hops_24h: u64,
    /// Hops per UTC day (`YYYY-MM-DD`), retained 30 days.
    pub hops_by_day: BTreeMap<String, u64>,
    /// Sessions moved at least once (stored pins).
    pub sessions_moved: usize,
    /// Leases served off a session's pin during a short/heuristic park in the
    /// last 24 hours (since daemon start; not persisted).
    #[serde(default)]
    pub detours_24h: u64,
    /// `false` when the pin file could not be read or written.
    pub persist_ok: bool,
}

#[derive(Default)]
struct State {
    file: PinFile,
    persist_ok: bool,
    /// `scheduler.session_pin_idle_days`; `None` (unarmed store) = default.
    idle_days: Option<u64>,
    /// Detour instants (epoch ms), trimmed to 24 h; memory-only.
    detours: std::collections::VecDeque<u64>,
    /// When the store was last queued for a write (epoch ms). A pin's
    /// in-memory `last_ms` advances on every request, so "touched since the
    /// last write" must be judged against this, not against `last_ms`.
    last_write_ms: u64,
    writer: Option<mpsc::SyncSender<()>>,
}

/// The pin store. Cheap to share (`Arc` inside).
#[derive(Default)]
pub struct SessionPins {
    state: Arc<Mutex<State>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for SessionPins {
    fn drop(&mut self) {
        // Closing the wake channel lets the writer flush the latest snapshot
        // before the daemon exits (graceful restart).
        self.lock().writer.take();
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = worker.join();
        }
    }
}

impl SessionPins {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Load `path` and start the writer. Called once at daemon startup.
    /// Never fails the daemon: a bad file degrades to an empty store.
    pub fn arm(&self, path: PathBuf, idle_days: u64) {
        let (file, read_ok) = match read_pins(&path) {
            Ok(file) => (file, true),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "session pin store unreadable; starting empty (new sessions get the priority-drain pick)"
                );
                let aside = path.with_extension(format!("json.corrupt-{}", now_ms()));
                if path.exists() {
                    if let Err(err) = std::fs::rename(&path, &aside) {
                        tracing::warn!(error = %err, "could not move the unreadable pin file aside");
                    }
                }
                (PinFile::default(), false)
            }
        };
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let shared = Arc::downgrade(&self.state);
        let spawned = std::thread::Builder::new()
            .name("session-pins".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    let Some(shared) = shared.upgrade() else {
                        break;
                    };
                    let snapshot = shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .file
                        .clone();
                    let ok = match write_pins(&path, &snapshot) {
                        Ok(()) => true,
                        Err(err) => {
                            tracing::warn!(error = %err, "session pin persistence failed");
                            false
                        }
                    };
                    shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .persist_ok = ok;
                }
            });
        let mut state = self.lock();
        state.file = file;
        state.persist_ok = read_ok;
        state.idle_days = Some(idle_days);
        match spawned {
            Ok(worker) => {
                state.writer = Some(tx);
                drop(state);
                *self
                    .worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(worker);
            }
            Err(err) => {
                state.persist_ok = false;
                tracing::warn!(error = %err, "session pin writer unavailable; pins are memory-only");
            }
        }
    }

    /// Resolve the account for one request of session `key`, recording an
    /// assignment or move. The decision and its record happen under ONE lock,
    /// so concurrent first requests of a session agree. Pins idle longer than
    /// `scheduler.session_pin_idle_days` are pruned when the store is written.
    pub fn resolve(
        &self,
        key: &str,
        snapshot: &PoolSnapshot,
        params: &SelectParams,
        group: Option<BackendGroup>,
        now: SystemTime,
        scope: RequestScope,
    ) -> Decision {
        let at_ms = epoch_ms(now);
        let mut state = self.lock();
        let idle_days = state
            .idle_days
            .unwrap_or_else(crate::config::schema::default_session_pin_idle_days);
        let decision = decide(
            state.file.pins.get(key),
            snapshot,
            params,
            group,
            now,
            scope,
        );
        let mut persist = false;
        match &decision {
            // A detour is still activity on the pin: touch it like a keep, or
            // idle pruning could drop an active session's pin mid-park.
            Decision::Keep(_) | Decision::Detour(_) => {
                if let Some(pin) = state.file.pins.get_mut(key) {
                    pin.last_ms = pin.last_ms.max(at_ms);
                }
                if at_ms.saturating_sub(state.last_write_ms) >= TOUCH_PERSIST.as_millis() as u64 {
                    persist = true;
                }
            }
            Decision::Assign(id) => {
                state.file.pins.insert(
                    key.to_string(),
                    SessionPin {
                        account: id.0.clone(),
                        left: Vec::new(),
                        first_ms: at_ms,
                        last_ms: at_ms,
                        moves: 0,
                    },
                );
                persist = true;
            }
            Decision::Move { from, to, reason } => {
                if let Some(pin) = state.file.pins.get_mut(key) {
                    if !pin.left.contains(&from.0) {
                        pin.left.push(from.0.clone());
                    }
                    pin.account = to.0.clone();
                    pin.last_ms = pin.last_ms.max(at_ms);
                    pin.moves = pin.moves.saturating_add(1);
                }
                state.file.hops.push(Hop {
                    at_ms,
                    from: from.0.clone(),
                    to: to.0.clone(),
                    reason: format!("{reason:?}"),
                });
                tracing::info!(from = %from, to = %to, ?reason, "session hop (hard limit)");
                persist = true;
            }
            Decision::Unserved => {}
        }
        if persist {
            state.last_write_ms = state.last_write_ms.max(at_ms);
            prune(&mut state.file, at_ms, idle_days);
            if let Some(writer) = &state.writer {
                if let Err(mpsc::TrySendError::Disconnected(())) = writer.try_send(()) {
                    tracing::warn!("session pin writer unavailable");
                }
            }
        }
        decision
    }

    /// Count one lease served OFF a session's pin during a short park (the
    /// caller records it only after the normal path actually leased an
    /// account other than the pin).
    pub fn record_detour(&self, now: SystemTime) {
        let at_ms = epoch_ms(now);
        let mut state = self.lock();
        state.detours.push_back(at_ms);
        let day_ago = at_ms.saturating_sub(24 * 3600 * 1000);
        while state.detours.front().is_some_and(|&t| t < day_ago) {
            state.detours.pop_front();
        }
    }

    /// Status counters at `now`.
    pub fn stats(&self, now: SystemTime) -> PinStats {
        let at_ms = epoch_ms(now);
        let state = self.lock();
        let mut stats = PinStats {
            persist_ok: state.persist_ok,
            ..PinStats::default()
        };
        let active_after = at_ms.saturating_sub(ACTIVE_WINDOW.as_millis() as u64);
        for pin in state.file.pins.values() {
            *stats.pinned.entry(pin.account.clone()).or_default() += 1;
            if pin.last_ms >= active_after {
                *stats.active.entry(pin.account.clone()).or_default() += 1;
            }
            if pin.moves > 0 {
                stats.sessions_moved += 1;
            }
        }
        let day_ago = at_ms.saturating_sub(24 * 3600 * 1000);
        stats.detours_24h = state.detours.iter().filter(|&&t| t >= day_ago).count() as u64;
        for hop in &state.file.hops {
            if hop.at_ms >= day_ago {
                stats.hops_24h += 1;
            }
            *stats.hops_by_day.entry(utc_day(hop.at_ms)).or_default() += 1;
        }
        stats
    }

    /// Current pin of `key` (tests, diagnostics).
    pub fn pin(&self, key: &str) -> Option<SessionPin> {
        self.lock().file.pins.get(key).cloned()
    }
}

fn prune(file: &mut PinFile, at_ms: u64, idle_days: u64) {
    let idle_ms = idle_days.saturating_mul(24 * 3600 * 1000);
    file.pins
        .retain(|_, pin| at_ms.saturating_sub(pin.last_ms) <= idle_ms);
    if file.pins.len() > MAX_PINS {
        let mut ages: Vec<u64> = file.pins.values().map(|p| p.last_ms).collect();
        ages.sort_unstable_by(|a, b| b.cmp(a));
        let cutoff = ages[MAX_PINS - 1];
        file.pins.retain(|_, pin| pin.last_ms >= cutoff);
    }
    let hop_cutoff = at_ms.saturating_sub(HOP_RETENTION.as_millis() as u64);
    file.hops.retain(|hop| hop.at_ms >= hop_cutoff);
}

fn read_pins(path: &Path) -> std::io::Result<PinFile> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PinFile {
                v: FILE_VERSION,
                ..PinFile::default()
            })
        }
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > FILE_LIMIT {
        return Err(std::io::Error::other("session pin file exceeds size limit"));
    }
    let parsed: PinFile = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    if parsed.v != FILE_VERSION {
        return Err(std::io::Error::other(format!(
            "unsupported session pin file version {}",
            parsed.v
        )));
    }
    Ok(parsed)
}

fn write_pins(path: &Path, file: &PinFile) -> std::io::Result<()> {
    let mut out = file.clone();
    out.v = FILE_VERSION;
    let bytes = serde_json::to_vec(&out).map_err(std::io::Error::other)?;
    crate::account_history::write_private_atomic(path, &bytes)
}

fn epoch_ms(at: SystemTime) -> u64 {
    crate::account_history::epoch_ms(at)
}

fn now_ms() -> u64 {
    epoch_ms(SystemTime::now())
}

/// `YYYY-MM-DD` (UTC) of an epoch-ms instant (civil-from-days, no deps).
pub fn utc_day(at_ms: u64) -> String {
    let days = (at_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SchedulerMode;
    use crate::scheduler::select::HARD_COOLDOWN_MIN;

    const HARD_COOLDOWN_SECS: u64 = HARD_COOLDOWN_MIN.as_secs();
    use crate::scheduler::window::{QuotaWindow, WindowSource};
    use crate::scheduler::AccountSnapshot;
    use std::collections::BTreeMap;

    const HOUR: u64 = 3600;
    const NOW: u64 = 2_000_000_000;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn params() -> SelectParams {
        SelectParams {
            five_hour_max: 0.90,
            seven_day_max: 0.99,
            fable_weekly_max: 0.98,
            mode: SchedulerMode::StickyWeighted,
            spill_on_five_hour: true,
            overlap_promote: false,
            seven_day_max_end: 0.99,
            usage_max_age: Duration::from_secs(600),
        }
    }

    fn window(utilization: f64, resets_in: u64, now: u64) -> QuotaWindow {
        QuotaWindow {
            utilization,
            resets_at: at(now + resets_in),
            fetched_at: at(now),
            source: WindowSource::UsagePoll,
        }
    }

    /// Claude account in drain tier `prio` with live 5h/7d utilization at `now`.
    pub(super) fn account(id: &str, prio: u32, u5: f64, u7: f64, now: u64) -> AccountSnapshot {
        let limits = crate::config::AccountLimits {
            priority: Some(prio),
            ..Default::default()
        };
        AccountSnapshot {
            overlap_start: None,
            id: AccountId(id.to_string()),
            healthy: true,
            auth_failure_status: None,
            credential_kind: "oauth",
            group: BackendGroup::Claude,
            five_hour: Some(window(u5, 2 * HOUR, now)),
            seven_day: Some(window(u7, 100 * HOUR, now)),
            scoped_limits: Vec::new(),
            scoped_cooldowns: Vec::new(),
            cooldown_until: None,
            cooldown_source: None,
            in_flight: 0,
            token_expires_at_ms: None,
            last_refresh_ms: None,
            paused: false,
            limits,
        }
    }

    pub(super) fn pool(accounts: Vec<AccountSnapshot>) -> PoolSnapshot {
        PoolSnapshot {
            accounts,
            current: BTreeMap::new(),
            fable_current: BTreeMap::new(),
            manual_pin: BTreeMap::new(),
        }
    }

    fn tech_andrew(tech_u5: f64, andrew_u5: f64) -> PoolSnapshot {
        pool(vec![
            account("andrew", 2, andrew_u5, 0.10, NOW),
            account("tech", 1, tech_u5, 0.10, NOW),
        ])
    }

    fn resolve(store: &SessionPins, key: &str, snap: &PoolSnapshot, now: u64) -> Decision {
        store.resolve(
            key,
            snap,
            &params(),
            Some(BackendGroup::Claude),
            at(now),
            RequestScope::NonFable,
        )
    }

    fn id(s: &str) -> AccountId {
        AccountId(s.to_string())
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "llmux-pins-test-{}-{}",
                std::process::id(),
                ulid::Ulid::new()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
        fn file(&self) -> PathBuf {
            self.0.join("session-pins.json")
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // ---- rule 1: first-request assignment ----

    #[test]
    fn first_request_assigns_priority_tier_and_records_pin() {
        let store = SessionPins::default();
        let snap = tech_andrew(0.10, 0.10);
        assert_eq!(
            resolve(&store, "s1", &snap, NOW),
            Decision::Assign(id("tech"))
        );
        let pin = store.pin("s1").expect("pinned");
        assert_eq!(pin.account, "tech");
        assert_eq!(pin.moves, 0);
        assert_eq!(
            resolve(&store, "s1", &snap, NOW + 5),
            Decision::Keep(id("tech"))
        );
    }

    #[test]
    fn new_session_picks_by_weight_within_the_serving_tier() {
        // Two tier-1 accounts: the one whose weekly budget is more perishable
        // (same headroom, resets sooner) wins — account_score, the same
        // ranking priority-drain uses inside a tier.
        let mut soon = account("soon", 1, 0.10, 0.50, NOW);
        soon.seven_day = Some(window(0.50, 10 * HOUR, NOW));
        let late = account("late", 1, 0.10, 0.50, NOW);
        let snap = pool(vec![late, soon, account("andrew", 2, 0.0, 0.0, NOW)]);
        let store = SessionPins::default();
        assert_eq!(
            resolve(&store, "s", &snap, NOW),
            Decision::Assign(id("soon"))
        );
    }

    #[test]
    fn concurrent_first_requests_of_one_session_get_the_same_account() {
        // Equal accounts in one tier: without the single lock, racing first
        // requests could each assign. They must all agree with the stored pin.
        let snap = pool(vec![
            account("a", 1, 0.10, 0.10, NOW),
            account("b", 1, 0.10, 0.10, NOW),
        ]);
        let store = std::sync::Arc::new(SessionPins::default());
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let store = std::sync::Arc::clone(&store);
                let snap = snap.clone();
                std::thread::spawn(move || match resolve(&store, "race", &snap, NOW) {
                    Decision::Assign(id) | Decision::Keep(id) => id,
                    other => panic!("unexpected {other:?}"),
                })
            })
            .collect();
        let got: Vec<AccountId> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let pinned = id(&store.pin("race").unwrap().account);
        assert!(got.iter().all(|a| a == &pinned), "{got:?} vs {pinned}");
    }

    // ---- rule 2: 5h headroom (soft) vs hard cap ----

    #[test]
    fn account_past_five_hour_headroom_takes_no_new_sessions() {
        let store = SessionPins::default();
        let snap = tech_andrew(0.93, 0.10);
        assert_eq!(
            resolve(&store, "new", &snap, NOW),
            Decision::Assign(id("andrew"))
        );
    }

    #[test]
    fn pinned_session_at_093_five_hour_does_not_hop() {
        let store = SessionPins::default();
        assert_eq!(
            resolve(&store, "s", &tech_andrew(0.50, 0.10), NOW),
            Decision::Assign(id("tech"))
        );
        for u5 in [0.90, 0.93, 0.99, 0.999] {
            assert_eq!(
                resolve(&store, "s", &tech_andrew(u5, 0.10), NOW + 60),
                Decision::Keep(id("tech")),
                "soft ceiling {u5} must not move a pinned session"
            );
        }
        assert_eq!(store.stats(at(NOW + 60)).hops_24h, 0);
    }

    #[test]
    fn every_account_past_headroom_still_serves_new_sessions() {
        // Both over 0.90 but under the hard cap: a new session must still be
        // served (best score), never refused.
        let store = SessionPins::default();
        let d = resolve(&store, "s", &tech_andrew(0.95, 0.92), NOW);
        assert!(matches!(d, Decision::Assign(_)), "{d:?}");
    }

    // ---- rule 3: hard-limit single move, pin, no flap back ----

    #[test]
    fn hard_five_hour_cap_moves_once_and_pins() {
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.50, 0.10), NOW);
        assert_eq!(
            resolve(&store, "s", &tech_andrew(1.0, 0.10), NOW + 60),
            Decision::Move {
                from: id("tech"),
                to: id("andrew"),
                reason: HardLimit::FiveHourCap
            }
        );
        let pin = store.pin("s").unwrap();
        assert_eq!((pin.account.as_str(), pin.moves), ("andrew", 1));
        assert_eq!(pin.left, vec!["tech".to_string()]);
        // Still capped: no second move.
        assert_eq!(
            resolve(&store, "s", &tech_andrew(1.0, 0.10), NOW + 120),
            Decision::Keep(id("andrew"))
        );
        let stats = store.stats(at(NOW + 120));
        assert_eq!(stats.hops_24h, 1);
        assert_eq!(stats.sessions_moved, 1);
    }

    #[test]
    fn no_flap_back_after_the_left_account_recovers() {
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.10, 0.10), NOW);
        resolve(&store, "s", &tech_andrew(1.0, 0.10), NOW + 60);
        // tech@ resets to 0 and is the priority tier again: the session stays.
        assert_eq!(
            resolve(&store, "s", &tech_andrew(0.0, 0.10), NOW + 6 * HOUR),
            Decision::Keep(id("andrew"))
        );
        // ...while a brand-new session goes back to the priority tier.
        assert_eq!(
            resolve(&store, "fresh", &tech_andrew(0.0, 0.10), NOW + 6 * HOUR),
            Decision::Assign(id("tech"))
        );
    }

    #[test]
    fn other_hard_limits_move_auth_pause_cooldown_weekly_gone() {
        type Mutator = fn(&mut AccountSnapshot);
        let cases: [(Mutator, HardLimit); 4] = [
            (|a| a.healthy = false, HardLimit::AuthDead),
            (|a| a.paused = true, HardLimit::Paused),
            (
                |a| {
                    a.cooldown_until = Some(at(NOW + 600));
                    a.cooldown_source = Some(crate::scheduler::CooldownSource::RetryAfter);
                },
                HardLimit::CoolingDown,
            ),
            (
                |a| a.seven_day = Some(window(0.995, 10 * HOUR, NOW)),
                HardLimit::SevenDayCap,
            ),
        ];
        for (mutate, reason) in cases {
            let store = SessionPins::default();
            resolve(&store, "s", &tech_andrew(0.10, 0.10), NOW);
            let mut snap = tech_andrew(0.10, 0.10);
            mutate(snap.accounts.iter_mut().find(|a| a.id.0 == "tech").unwrap());
            assert_eq!(
                resolve(&store, "s", &snap, NOW + 1),
                Decision::Move {
                    from: id("tech"),
                    to: id("andrew"),
                    reason
                }
            );
        }
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.10, 0.10), NOW);
        let snap = pool(vec![account("andrew", 2, 0.1, 0.1, NOW)]);
        assert!(matches!(
            resolve(&store, "s", &snap, NOW + 1),
            Decision::Move {
                reason: HardLimit::Gone,
                ..
            }
        ));
    }

    #[test]
    fn stale_usage_and_weekly_selection_ceiling_do_not_move_a_pin() {
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.10, 0.10), NOW);
        // Usage fetched an hour ago (stale) — not a hard limit.
        let mut snap = tech_andrew(0.10, 0.10);
        for a in &mut snap.accounts {
            a.five_hour = Some(window(0.5, HOUR, NOW - HOUR));
            a.seven_day = Some(window(0.5, 50 * HOUR, NOW - HOUR));
        }
        assert_eq!(
            resolve(&store, "s", &snap, NOW + 1),
            Decision::Keep(id("tech"))
        );
    }

    #[test]
    fn fallback_capped_moves_again_and_reuses_a_left_account_only_when_nothing_else_serves() {
        let three = |tech: f64, andrew: f64, spare: f64| {
            pool(vec![
                account("andrew", 2, andrew, 0.1, NOW),
                account("tech", 1, tech, 0.1, NOW),
                account("spare", 3, spare, 0.1, NOW),
            ])
        };
        let store = SessionPins::default();
        resolve(&store, "s", &three(0.1, 0.1, 0.1), NOW);
        resolve(&store, "s", &three(1.0, 0.1, 0.1), NOW + 1); // tech → andrew
                                                              // andrew capped, tech recovered: go to spare, NOT back to tech.
        assert_eq!(
            resolve(&store, "s", &three(0.0, 1.0, 0.1), NOW + 2),
            Decision::Move {
                from: id("andrew"),
                to: id("spare"),
                reason: HardLimit::FiveHourCap
            }
        );
        // Ratified exception: every never-left account is capped, so the
        // left account is reused rather than fail the request (hop counted).
        assert_eq!(
            resolve(&store, "s", &three(0.0, 1.0, 1.0), NOW + 3),
            Decision::Move {
                from: id("spare"),
                to: id("tech"),
                reason: HardLimit::FiveHourCap
            }
        );
        assert_eq!(store.stats(at(NOW + 3)).hops_24h, 3, "every move counts");
    }

    #[test]
    fn all_accounts_hard_limited_is_unserved_and_keeps_the_pin() {
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
        assert_eq!(
            resolve(&store, "s", &tech_andrew(1.0, 1.0), NOW + 1),
            Decision::Unserved
        );
        assert_eq!(store.pin("s").unwrap().account, "tech");
        assert_eq!(store.stats(at(NOW + 1)).hops_24h, 0);
    }

    // ---- persistence + fail-safe ----

    #[test]
    fn pins_survive_restart_private_file_no_raw_session_ids() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let key = session_key(Some("t"), Some("orch-7"), None).unwrap();
        {
            let store = SessionPins::default();
            store.arm(dir.file(), 14);
            resolve(&store, &key, &tech_andrew(0.1, 0.1), NOW);
            resolve(&store, "other", &tech_andrew(0.95, 0.1), NOW);
        } // drop flushes the writer
        let mode = std::fs::metadata(dir.file()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert!(
            !text.contains("orch-7"),
            "raw session name must not be stored"
        );
        let store = SessionPins::default();
        store.arm(dir.file(), 14);
        // A pin from before the restart holds even though tech@ is now past
        // its new-session headroom.
        assert_eq!(
            resolve(&store, &key, &tech_andrew(0.95, 0.1), NOW + 10),
            Decision::Keep(id("tech"))
        );
        assert_eq!(store.pin("other").unwrap().account, "andrew");
        assert!(store.stats(at(NOW + 10)).persist_ok);
    }

    #[test]
    fn corrupt_pin_file_degrades_to_empty_store_and_is_moved_aside() {
        let dir = TempDir::new();
        std::fs::write(dir.file(), b"{not json").unwrap();
        let store = SessionPins::default();
        store.arm(dir.file(), 14);
        assert!(!store.stats(at(NOW)).persist_ok);
        // Requests still resolve (priority-drain pick for a new session).
        assert_eq!(
            resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW),
            Decision::Assign(id("tech"))
        );
        let aside = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains("corrupt"));
        assert!(aside, "corrupt file kept for forensics");
        drop(store);
        // The fresh store persisted cleanly over the moved-aside file.
        let reloaded = SessionPins::default();
        reloaded.arm(dir.file(), 14);
        assert_eq!(reloaded.pin("s").unwrap().account, "tech");
        assert!(reloaded.stats(at(NOW)).persist_ok);
    }

    #[test]
    fn frequent_touches_still_persist_last_use_hourly() {
        // Requests every 30 min: each touch is < 1h after the previous one,
        // but the store must still persist the advancing last_ms at least
        // hourly, or a restart would reload a stale last_ms and prune a live pin.
        let dir = TempDir::new();
        {
            let store = SessionPins::default();
            store.arm(dir.file(), 14);
            for step in 0..=3 {
                resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW + step * 1800);
            }
        }
        let reloaded = SessionPins::default();
        reloaded.arm(dir.file(), 14);
        let last = reloaded.pin("s").unwrap().last_ms;
        assert!(
            last >= (NOW + 3600) * 1000,
            "persisted last_ms {last} is stale"
        );
    }

    fn park(snap: &mut PoolSnapshot, who: &str, secs: u64, retry_after: bool) {
        let a = snap.accounts.iter_mut().find(|a| a.id.0 == who).unwrap();
        a.cooldown_until = Some(at(NOW + secs));
        a.cooldown_source = Some(if retry_after {
            crate::scheduler::CooldownSource::RetryAfter
        } else {
            crate::scheduler::CooldownSource::Heuristic
        });
    }

    fn fable_park(snap: &mut PoolSnapshot, who: &str, secs: u64) {
        use crate::scheduler::{Cooldown429Reason, CooldownScope, ModelScopedCooldown};
        let a = snap.accounts.iter_mut().find(|a| a.id.0 == who).unwrap();
        a.scoped_cooldowns = vec![ModelScopedCooldown {
            scope: CooldownScope::ModelScoped("Fable".into()),
            until: at(NOW + secs),
            set_at: at(NOW),
            reason: Cooldown429Reason::FableSuspectSnapshotMismatch,
        }];
    }

    #[test]
    fn heuristic_429_park_does_not_move_the_pin_it_detours() {
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
        let mut snap = tech_andrew(0.1, 0.1);
        park(&mut snap, "tech", 8, false);
        assert_eq!(
            resolve(&store, "s", &snap, NOW + 1),
            Decision::Detour(id("tech"))
        );
        assert_eq!(store.pin("s").unwrap().account, "tech");
        // Even a LONG heuristic park is not upstream-mandated: still a detour.
        let mut long = tech_andrew(0.1, 0.1);
        park(&mut long, "tech", HARD_COOLDOWN_SECS * 4, false);
        assert_eq!(
            resolve(&store, "s", &long, NOW + 2),
            Decision::Detour(id("tech"))
        );
        // Park lapsed: back on the pin with no hop.
        assert_eq!(
            resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW + 20),
            Decision::Keep(id("tech"))
        );
        let stats = store.stats(at(NOW + 20));
        assert_eq!(stats.hops_24h, 0);
        assert_eq!(stats.detours_24h, 0, "resolve itself never counts a detour");
        store.record_detour(at(NOW + 20));
        assert_eq!(store.stats(at(NOW + 20)).detours_24h, 1);
    }

    #[test]
    fn detour_touches_the_pin_so_idle_pruning_keeps_it() {
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
        let near_idle = NOW + 13 * 24 * HOUR;
        let mut snap = tech_andrew(0.1, 0.1);
        park(&mut snap, "tech", 8, false);
        for a in &mut snap.accounts {
            a.cooldown_until = a.cooldown_until.map(|_| at(near_idle + 8));
        }
        assert_eq!(
            resolve(&store, "s", &snap, near_idle),
            Decision::Detour(id("tech"))
        );
        // Another session's write two days later must not prune "s".
        resolve(
            &store,
            "other",
            &tech_andrew(0.1, 0.1),
            near_idle + 2 * 24 * HOUR,
        );
        assert_eq!(store.pin("s").unwrap().account, "tech");
    }

    #[test]
    fn retry_after_at_or_below_threshold_does_not_move_above_moves_once() {
        let limit = HARD_COOLDOWN_SECS;
        for secs in [30, limit] {
            let store = SessionPins::default();
            resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
            let mut snap = tech_andrew(0.1, 0.1);
            park(&mut snap, "tech", secs, true);
            assert_eq!(
                resolve(&store, "s", &snap, NOW),
                Decision::Detour(id("tech")),
                "retry-after {secs}s must not move"
            );
        }
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
        let mut snap = tech_andrew(0.1, 0.1);
        park(&mut snap, "tech", limit + 1, true);
        assert_eq!(
            resolve(&store, "s", &snap, NOW),
            Decision::Move {
                from: id("tech"),
                to: id("andrew"),
                reason: HardLimit::CoolingDown
            }
        );
        assert_eq!(
            resolve(&store, "s", &snap, NOW + 1),
            Decision::Keep(id("andrew"))
        );
        assert_eq!(store.stats(at(NOW + 1)).hops_24h, 1);
    }

    #[test]
    fn fable_park_never_moves_a_non_fable_request_and_long_one_moves_fable() {
        let mut snap = tech_andrew(0.1, 0.1);
        fable_park(&mut snap, "tech", 3600);
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
        assert_eq!(
            resolve(&store, "s", &snap, NOW + 1),
            Decision::Keep(id("tech"))
        );
        let fable = |store: &SessionPins, snap: &PoolSnapshot| {
            store.resolve(
                "s",
                snap,
                &params(),
                Some(BackendGroup::Claude),
                at(NOW + 2),
                RequestScope::Fable,
            )
        };
        assert!(matches!(
            fable(&store, &snap),
            Decision::Move {
                reason: HardLimit::CoolingDown,
                ..
            }
        ));
        let mut short = tech_andrew(0.1, 0.1);
        fable_park(&mut short, "tech", 60);
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
        assert_eq!(fable(&store, &short), Decision::Detour(id("tech")));
    }

    #[test]
    fn degraded_pick_never_moves_a_session_onto_a_parked_account() {
        // Every account heuristically parked (degraded mode): pick_scoped
        // would still return a parked account; the session must not move.
        let store = SessionPins::default();
        resolve(&store, "s", &tech_andrew(0.1, 0.1), NOW);
        let mut snap = tech_andrew(0.1, 0.1);
        park(&mut snap, "tech", 30, false);
        park(&mut snap, "andrew", 30, false);
        assert_eq!(
            resolve(&store, "s", &snap, NOW + 1),
            Decision::Detour(id("tech"))
        );
        assert_eq!(store.pin("s").unwrap().account, "tech");
        assert_eq!(resolve(&store, "new", &snap, NOW + 1), Decision::Unserved);
        assert_eq!(store.stats(at(NOW + 1)).hops_24h, 0);
    }

    #[test]
    fn manual_pin_on_a_capped_account_keeps_the_tier_order_for_new_sessions() {
        // Operator pinned tier-3 "spare", which is now at a full 5h window.
        // A new session must get the priority-drain pick among the rest
        // (tier-1 tech), not the best raw score (fresh tier-2 andrew).
        let mut snap = pool(vec![
            account("andrew", 2, 0.0, 0.0, NOW),
            account("tech", 1, 0.5, 0.6, NOW),
            account("spare", 3, 1.0, 0.1, NOW),
        ]);
        snap.manual_pin.insert(
            BackendGroup::Claude,
            crate::scheduler::ManualPin {
                account: id("spare"),
                until: at(NOW + HOUR),
            },
        );
        let store = SessionPins::default();
        assert_eq!(
            resolve(&store, "s", &snap, NOW),
            Decision::Assign(id("tech"))
        );
    }

    #[test]
    fn idle_pins_are_pruned_at_write_time() {
        let store = SessionPins::default();
        resolve(&store, "old", &tech_andrew(0.1, 0.1), NOW);
        let later = NOW + 15 * 24 * HOUR;
        resolve(&store, "new", &tech_andrew(0.1, 0.1), later);
        assert!(store.pin("old").is_none(), "idle > 14 days pruned");
        assert!(store.pin("new").is_some());
    }

    // ---- keys ----

    #[test]
    fn session_key_prefers_name_then_claude_session_and_scopes_by_tenant() {
        let uid = r#"{"device_id":"d1","account_uuid":"x","session_id":"s1"}"#;
        let uid_other_account = r#"{"device_id":"d1","account_uuid":"y","session_id":"s1"}"#;
        let by_name = session_key(Some("t"), Some("orch"), Some(uid));
        assert_eq!(by_name, session_key(Some("t"), Some("orch"), None));
        assert_ne!(by_name, session_key(Some("t"), None, Some(uid)));
        assert_eq!(
            session_key(Some("t"), None, Some(uid)),
            session_key(Some("t"), None, Some(uid_other_account)),
            "account_uuid is not session identity"
        );
        assert_ne!(
            session_key(Some("t"), Some("orch"), None),
            session_key(Some("u"), Some("orch"), None)
        );
        assert_eq!(session_key(Some("t"), None, None), None);
        assert_eq!(session_key(Some("t"), None, Some("  ")), None);
        let key = by_name.unwrap();
        assert_eq!(key.len(), 32);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn utc_day_formats_civil_dates() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(1_797_206_400_000), "2026-12-14");
        assert_eq!(utc_day(951_782_400_000), "2000-02-29");
    }

    // ---- replay harness (ignored; run against a real activity log) ----

    /// Replays an `activity.jsonl` through the recorded (old) routing and the
    /// `sticky-weighted` pin store, printing COUNTS ONLY (never prompts,
    /// excerpts, tokens or raw session ids). Run:
    ///
    /// ```text
    /// LLMUX_REPLAY_ACTIVITY=~/.local/state/llmux/activity.jsonl \
    /// LLMUX_REPLAY_PRIORITY='claude:tech@x=1,claude:andrew@y=2' \
    /// cargo test --lib replay_activity -- --ignored --nocapture
    /// ```
    ///
    /// Model: the OLD scheduler routed every request to the account-wide
    /// current, so the account each request was recorded on IS the old
    /// decision. A priority account that is not the current at time t was
    /// gated (5h headroom spill, weekly ceiling or overlap promotion). The
    /// AFTER pass feeds `SessionPins::resolve` a snapshot where such a gated
    /// account sits at `gated_u5`: 0.95 (EXPECTED — past the new-session
    /// headroom, under the hard cap) or 1.0 (UPPER BOUND — every spill
    /// treated as a hard 5h cap). The log carries no 429/401 on claude, so
    /// no other hard limit is modeled.
    #[test]
    #[ignore = "needs LLMUX_REPLAY_ACTIVITY; prints a report"]
    fn replay_activity() {
        use std::collections::{BTreeMap, BTreeSet, HashMap};
        use std::io::BufRead;
        #[derive(serde::Deserialize)]
        struct Row {
            ts_ms: Option<u64>,
            group: Option<String>,
            account: Option<String>,
            session_name: Option<String>,
            user_id: Option<String>,
            tenant: Option<String>,
        }
        let Ok(path) = std::env::var("LLMUX_REPLAY_ACTIVITY") else {
            eprintln!("LLMUX_REPLAY_ACTIVITY unset");
            return;
        };
        let since_ms: u64 = std::env::var("LLMUX_REPLAY_SINCE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let prio: HashMap<String, u32> = std::env::var("LLMUX_REPLAY_PRIORITY")
            .unwrap_or_default()
            .split(',')
            .filter_map(|kv| {
                let (k, v) = kv.split_once('=')?;
                Some((k.trim().to_string(), v.trim().parse().ok()?))
            })
            .collect();
        let file = std::fs::File::open(&path).expect("open activity log");
        let mut rows: Vec<(u64, String, String)> = Vec::new(); // (ts, key, account)
        let mut skipped_unkeyed = 0u64;
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { continue };
            let Ok(row) = serde_json::from_str::<Row>(&line) else {
                continue;
            };
            if row.group.as_deref() != Some("claude") {
                continue;
            }
            let (Some(ts), Some(account)) = (row.ts_ms, row.account) else {
                continue;
            };
            if ts < since_ms {
                continue;
            }
            match session_key(
                row.tenant.as_deref(),
                row.session_name.as_deref(),
                row.user_id.as_deref(),
            ) {
                Some(key) => rows.push((ts, key, account)),
                None => skipped_unkeyed += 1,
            }
        }
        rows.sort_by_key(|r| r.0);
        let accounts: BTreeSet<String> = rows.iter().map(|r| r.2.clone()).collect();
        let day = |ts: u64| utc_day(ts.saturating_sub(9 * 3600 * 1000)); // AKST
        let prio_of = |a: &str| prio.get(a).copied().unwrap_or(u32::MAX);

        // BEFORE: recorded routing.
        let mut last: HashMap<&str, &str> = HashMap::new();
        let mut used: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        let mut before_hops: BTreeMap<String, u64> = BTreeMap::new();
        for (ts, key, account) in &rows {
            if let Some(prev) = last.insert(key, account) {
                if prev != account {
                    *before_hops.entry(day(*ts)).or_default() += 1;
                }
            }
            used.entry(key).or_default().insert(account);
        }
        let sessions = used.len();
        let multi_before = used.values().filter(|s| s.len() > 1).count();

        let run = |gated_u5: f64| {
            let store = SessionPins::default();
            let mut p = params();
            p.overlap_promote = false;
            let mut hops: BTreeMap<String, u64> = BTreeMap::new();
            let mut assigned: BTreeMap<String, u64> = BTreeMap::new();
            let mut used: HashMap<&str, BTreeSet<String>> = HashMap::new();
            let mut gated_spans: BTreeMap<String, (u64, u64)> = BTreeMap::new();
            let mut current: Option<&str> = None;
            let mut last_seen: HashMap<&str, (u64, String)> = HashMap::new();
            for (ts, key, account) in &rows {
                let now_s = ts / 1000;
                // Old current moved off a better tier → that tier was gated.
                if current != Some(account.as_str()) {
                    let newly_gated = current.is_some_and(|c| prio_of(c) < prio_of(account));
                    if newly_gated {
                        let at_risk = last_seen
                            .values()
                            .filter(|(seen, pinned)| {
                                ts.saturating_sub(*seen) <= 3600 * 1000
                                    && Some(pinned.as_str()) == current
                            })
                            .count() as u64;
                        let entry = gated_spans.entry(day(*ts)).or_default();
                        entry.0 += 1;
                        entry.1 = entry.1.max(at_risk);
                    }
                    current = Some(account.as_str());
                }
                let snap = pool(
                    accounts
                        .iter()
                        .map(|a| {
                            let gated = prio_of(a) < prio_of(account);
                            let u5 = if gated { gated_u5 } else { 0.10 };
                            account_with(a, prio_of(a), u5, now_s)
                        })
                        .collect(),
                );
                let got = match store.resolve(
                    key,
                    &snap,
                    &p,
                    Some(BackendGroup::Claude),
                    at(now_s),
                    RequestScope::NonFable,
                ) {
                    Decision::Assign(id) => {
                        *assigned.entry(id.0.clone()).or_default() += 1;
                        id.0
                    }
                    Decision::Keep(id) => id.0,
                    Decision::Move { to, .. } => {
                        *hops.entry(day(*ts)).or_default() += 1;
                        to.0
                    }
                    Decision::Detour(_) | Decision::Unserved => account.clone(),
                };
                last_seen.insert(key, (*ts, got.clone()));
                used.entry(key).or_default().insert(got);
            }
            let multi = used.values().filter(|s| s.len() > 1).count();
            (hops, multi, assigned, gated_spans)
        };
        let (exp_hops, exp_multi, exp_assigned, gated) = run(0.95);
        let (ub_hops, ub_multi, _, _) = run(1.0);
        let all_days: BTreeSet<String> = rows.iter().map(|r| day(r.0)).collect();
        let days: BTreeSet<&String> = all_days.iter().collect();
        println!(
            "REPLAY requests={} sessions={sessions} unkeyed_skipped={skipped_unkeyed}",
            rows.len()
        );
        println!("day(AKST)   before  after_expected  after_upper  prio1_gated_spans  max_prio1_sessions_at_risk");
        for d in days {
            let (spans, risk) = gated.get(d).copied().unwrap_or((0, 0));
            println!(
                "{d}  {:>6}  {:>14}  {:>11}  {:>17}  {:>26}",
                before_hops.get(d).copied().unwrap_or(0),
                exp_hops.get(d).copied().unwrap_or(0),
                ub_hops.get(d).copied().unwrap_or(0),
                spans,
                risk
            );
        }
        println!(
            "TOTAL hops before={} after_expected={} after_upper={}",
            before_hops.values().sum::<u64>(),
            exp_hops.values().sum::<u64>(),
            ub_hops.values().sum::<u64>()
        );
        println!(
            "SESSIONS >1 account: before={multi_before} after_expected={exp_multi} after_upper={ub_multi} (of {sessions})"
        );
        for (a, n) in &exp_assigned {
            let short: String = a.split('@').next().unwrap_or(a).to_string();
            println!("ASSIGNED {short}@… sessions={n}");
        }
    }

    fn account_with(id: &str, prio: u32, u5: f64, now: u64) -> AccountSnapshot {
        account(id, prio, u5, 0.10, now)
    }
}
