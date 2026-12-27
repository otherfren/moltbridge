use serde::Serialize;

pub(super) const MB: u64 = 1024 * 1024;
const RESERVE: u64 = 64 * MB;
const RESUME: u64 = 80 * MB;
/// File bytes per payload byte, the most the load runs settled at.
const PER_PAYLOAD: u64 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum State {
    #[default]
    Ok,
    Warning,
    Paused(Reason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Reason {
    Budget,
    Disk,
}

#[derive(Serialize)]
pub(super) struct Storage {
    #[serde(skip)]
    pub state: State,
    #[serde(rename = "state")]
    name: &'static str,
    pub reason: Option<Reason>,
    payload: u64,
    pub used: u64,
    file: Option<u64>,
    budget: u64,
    remaining: u64,
    pub disk_free: Option<u64>,
    disk_min_free: Option<u64>,
}

pub(super) fn disk(dir: &std::path::Path) -> Option<(u64, u64)> {
    let s = rustix::fs::statvfs(dir).ok()?;
    Some((s.f_bavail.saturating_mul(s.f_frsize), s.f_blocks.saturating_mul(s.f_frsize)))
}

pub(super) fn is_full(free: u64) -> bool {
    free < RESERVE
}

/// Until intake would resume.
pub(super) async fn room(mut free: impl FnMut() -> Option<u64>, pause: std::time::Duration) {
    while free().is_some_and(|free| free <= RESUME) {
        tokio::time::sleep(pause).await;
    }
}

pub(super) fn current(config: &super::config::Config, payload: u64, disk: Option<(u64, u64)>, before: State) -> Storage {
    let (free, total) = disk.unzip();
    let min = config.min_free.or_else(|| total.map(|n| (n / 10).min(1024 * MB)));
    let file = crate::store::Store::file_bytes(&config.data_dir);
    measure(payload, file, config.budget, min, free, before)
}

/// As `current`, from the state of the last look on; a change is logged.
pub(super) fn watched(
    config: &super::config::Config, payload: u64, disk: fn(&std::path::Path) -> Option<(u64, u64)>, last: &std::sync::Mutex<State>,
) -> Storage {
    use super::log;
    let mut state = last.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let s = current(config, payload, disk(&config.data_dir), *state);
    if *state != s.state {
        *state = s.state;
        let line = match s.state {
            State::Ok => log::info("storage_ok"),
            State::Warning => log::warn("storage_warning"),
            State::Paused(reason) => log::alert("storage_paused").with("reason", log::word(reason)),
        };
        let free = s.disk_free.map_or_else(|| "unknown".into(), |n| n.to_string());
        line.with("used", s.used).with("free", free).write();
    }
    s
}

pub(super) fn measure(
    payload: u64, file: Option<u64>, budget: u64, disk_min_free: Option<u64>, disk_free: Option<u64>, before: State,
) -> Storage {
    let used = payload.saturating_mul(PER_PAYLOAD).min(file.unwrap_or(u64::MAX));
    let at = |percent: u128| u128::from(used) * 100 >= u128::from(budget) * percent;
    let paused = matches!(before, State::Paused(_));
    let warned = before != State::Ok;
    let low = disk_free.zip(disk_min_free).is_some_and(|(free, min)| {
        if warned { u128::from(free) * 10 <= u128::from(min) * 11 } else { free < min }
    });
    let state = if disk_free.is_some_and(|free| is_full(free) || paused && free <= RESUME) {
        State::Paused(Reason::Disk)
    } else if at(if paused { 85 } else { 90 }) {
        State::Paused(Reason::Budget)
    } else if low || at(if warned { 75 } else { 80 }) {
        State::Warning
    } else {
        State::Ok
    };
    let (name, reason) = match state {
        State::Ok => ("ok", None),
        State::Warning => ("warning", None),
        State::Paused(why) => ("paused", Some(why)),
    };
    let room = (budget - budget / 10).saturating_sub(used);
    let remaining = match (reason, disk_free) {
        (Some(_), _) => 0,
        (_, Some(free)) => room.min(free.saturating_sub(RESERVE)),
        _ => room,
    };
    Storage { state, name, reason, payload, used, file, budget, remaining, disk_free, disk_min_free }
}

#[cfg(test)]
mod tests {
    use super::*;
    use State::*;

    #[tokio::test]
    async fn a_full_disk_is_waited_out() {
        let wait = |frees: &'static [Option<u64>]| async move {
            let mut left = frees.iter().copied();
            room(|| left.next().expect("asked too often"), std::time::Duration::ZERO).await;
            left.count()
        };
        assert_eq!(wait(&[Some(0), Some(70 * MB), Some(81 * MB)]).await, 0);
        assert_eq!(wait(&[None, Some(0)]).await, 1);
    }

    #[test]
    fn storage_edges() {
        let budget = Paused(Reason::Budget);
        let disk = Paused(Reason::Disk);
        for (previous, used, free, next) in [
            (Ok, 799, 100, Ok), (Ok, 800, 100, Warning),
            (Ok, 899, 100, Warning), (Ok, 900, 100, budget),
            (budget, 850, 120, budget), (budget, 849, 120, Warning),
            (Warning, 750, 120, Warning), (Warning, 749, 120, Ok),
            (Ok, 0, 99, Warning), (Ok, 0, 64, Warning), (Ok, 0, 63, disk),
            (disk, 0, 80, disk), (disk, 0, 81, Warning),
            (Warning, 0, 110, Warning), (Warning, 0, 111, Ok),
            (disk, 900, 120, budget), (budget, 0, 63, disk), (disk, 0, 120, Ok),
        ] {
            let s = measure(used, Some(used), 1000, Some(100 * MB), Some(free * MB), previous);
            assert_eq!(s.state, next, "{previous:?} {used} {free}");
        }
        let s = measure(301, None, 1000, None, None, disk);
        assert_eq!((s.used, s.remaining, s.state), (903, 0, budget));
        let s = measure(20, Some(80), 1000, None, Some(64 * MB + 3), Ok);
        assert_eq!((s.used, s.remaining), (60, 3));
    }
}
