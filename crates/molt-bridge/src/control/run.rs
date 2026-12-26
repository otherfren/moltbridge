use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::watch;

use super::commands::Bridge;
use super::config::Config;
use super::marker::{Marker, Standing};
use super::waits::Waits;
use super::{check, log, socket, Done, Fail};
use crate::flow::answers::{self, Answers};
use crate::flow::gate::Gate;
use crate::flow::submit::{self, Submitter};
use crate::flow::unless;
use crate::store::{self, Store};
use crate::{consulate, telegram};

/// Above the grace that answers on their way get. The service file allows more.
const STOP_MAX: Duration = Duration::from_secs(25);

/// Between two lines about the index being made.
const PROGRESS: Duration = Duration::from_secs(5);

/// Between looks at a full disk.
const FULL: Duration = Duration::from_secs(10);

pub(super) fn restored() -> Fail {
    Fail::operator(
        "The state was restored or copied. Starting it can repeat messages and requests.\n\
         To start anyway: molt-bridge run --accept-restored-state",
    )
}

fn indexing(now: Instant, next: &mut Instant, done: u64, total: u64) -> Option<log::Line> {
    if now < *next {
        return None;
    }
    *next = now + PROGRESS;
    Some(log::info("making_index").with("done", done).with("total", total))
}

/// `None` before the setup.
pub(super) fn open(config: &Config) -> Done<Option<Store>> {
    open_unless(config, &AtomicBool::new(false))
}

/// Also `None` if `stop` cut the making of the index short.
fn open_unless(config: &Config, stop: &AtomicBool) -> Done<Option<Store>> {
    let mut next = Instant::now() + PROGRESS;
    let mut reached = (0, 0);
    let mut progress = |done, total| {
        if let Some(line) = indexing(Instant::now(), &mut next, done, total) {
            line.write();
        }
        reached = (done, total);
        !stop.load(Ordering::Relaxed)
    };
    match Store::open_with(&config.data_dir, &config.key_file, &mut progress) {
        Ok(store) => Ok(Some(store)),
        Err(store::Error::Missing) => Ok(None),
        Err(store::Error::Stopped) => {
            log::info("making_index_stopped").with("done", reached.0).with("total", reached.1).write();
            Ok(None)
        }
        Err(store::Error::Io(_)) if !config.key_file.exists() => {
            Err(missing_key())
        }
        Err(e) => Err(e.into()),
    }
}

pub(super) fn block_on<T>(work: impl Future<Output = T>) -> Done<T> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
    let runtime = runtime.map_err(|e| Fail::new(format!("runtime: {}", e)))?;
    let out = runtime.block_on(work);
    // a name lookup may still hang
    runtime.shutdown_background();
    Ok(out)
}

/// The same, but a signal to end is an error, so that what has to be put back is.
pub(super) fn unless_ended<T>(work: impl Future<Output = T>) -> Done<T> {
    block_on(async {
        let signals = [SignalKind::terminate(), SignalKind::hangup(), SignalKind::interrupt()].map(signal);
        let [Ok(mut term), Ok(mut hup), Ok(mut int)] = signals else { return Err(Fail::new("no signal handler")) };
        tokio::select! {
            biased;
            _ = term.recv() => {}
            _ = hup.recv() => {}
            _ = int.recv() => {}
            done = work => return Ok(done),
        }
        Err(Fail::new("interrupted"))
    })?
}

pub(super) fn missing_key() -> Fail {
    Fail::operator("The key file is missing. Without it the state cannot be read.")
}

pub(super) fn unfinished() -> Fail {
    Fail::operator("The setup is not finished: run setup again.")
}

pub(super) fn run(load: impl FnOnce() -> Done<Config>, accept_restored: bool) -> Done<()> {
    block_on(async {
        // the first process of a container gets no default for a signal: what comes before this is lost
        let mut signals = Signals::new()?;
        let config = load()?;
        let places = [Some(config.data_dir.clone()), config.marker_file.parent().map(Into::into)];
        let free = || places.iter().flatten().filter_map(|p| super::storage::disk(p)).map(|(free, _)| free).min();
        let ended = open_and_serve(config, accept_restored, &mut signals).await;
        await_room(&ended, &mut signals, free, FULL).await;
        ended
    })?
}

/// On a full disk, as systemd gives up after a few quick restarts.
async fn await_room(ended: &Done<()>, signals: &mut Signals, free: impl Fn() -> Option<u64>, pause: Duration) {
    let Err(Fail { code: super::FAILED, text }) = ended else { return };
    if signals.asked || !free().is_some_and(super::storage::is_full) {
        return;
    }
    log::alert("disk_full").with("error", text.replace('\n', " ")).write();
    tokio::select! {
        () = signals.ended() => {}
        () = super::storage::room(free, pause) => {}
    }
}

/// What asks the bridge to end.
pub(super) struct Signals {
    term: Signal,
    int: Signal,
    asked: bool,
}

impl Signals {
    fn new() -> Done<Signals> {
        match [SignalKind::terminate(), SignalKind::interrupt()].map(signal) {
            [Ok(term), Ok(int)] => Ok(Signals { term, int, asked: false }),
            _ => Err(Fail::new("no signal handler")),
        }
    }

    pub(super) async fn ended(&mut self) {
        tokio::select! { _ = self.term.recv() => {}, _ = self.int.recv() => {} }
        self.asked = true;
    }

    /// The runtime sees a signal only once it waits.
    pub(super) async fn asked_by_now(&mut self) -> bool {
        self.asked || tokio::time::timeout(Duration::from_millis(1), self.ended()).await.is_ok()
    }
}

/// `work` on another thread, as the runtime hears no signal while its own is busy. It is told of a stop and ends itself.
async fn heard<T: Send + 'static>(signals: &mut Signals, work: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> T {
    let stop = Arc::new(AtomicBool::new(signals.asked_by_now().await));
    let told = stop.clone();
    let mut working = tokio::task::spawn_blocking(move || work(&told));
    let done = tokio::select! {
        biased;
        () = signals.ended() => {
            stop.store(true, Ordering::Relaxed);
            working.await
        }
        done = &mut working => done,
    };
    done.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
}

async fn open_and_serve(config: Config, accept_restored: bool, signals: &mut Signals) -> Done<()> {
    let places = config.clone();
    let store = match heard(signals, move |stop| open_unless(&places, stop)).await? {
        Some(store) => store,
        None if signals.asked => return Ok(()),
        None => return Err(Fail::operator("No bridge here yet: run setup first.")),
    };
    let marker = Marker::new(&config.marker_file)?;
    let bot = if store.is_bridge() {
        None
    } else {
        match (store.bot()?, store.current_door_key()?) {
            (Some(bot), Some(_)) => Some(bot),
            _ => return Err(unfinished()),
        }
    };
    match marker.standing(&store)? {
        Standing::Current => marker.update(&store)?,
        Standing::New => return Err(unfinished()),
        Standing::Old if accept_restored => {
            marker.start(&store)?;
            log::warn("restored_state_accepted").write();
        }
        Standing::Old => return Err(restored()),
    }

    let Some(bot) = bot else {
        let machine = Arc::new(super::mode::machine(config, store)?);
        if signals.asked_by_now().await {
            log::info("stopped").write();
            return Ok(());
        }
        return super::mode::serve(machine, marker, signals).await;
    };
    let bridge = Arc::new(bridge(config, store, bot)?);
    if signals.asked_by_now().await {
        log::info("stopped").write();
        return Ok(());
    }
    serve(bridge, marker, signals).await
}

pub(super) fn bridge(config: Config, store: Store, bot: store::Bot) -> Done<Bridge> {
    let telegram = telegram::Api::new(config.telegram_client().map_err(Fail::operator)?, bot.token);
    Ok(Bridge {
        telegram: Arc::new(telegram.map_err(|e| Fail::new(e.to_string()))?),
        door: Arc::new(consulate::Api::new(config.door_client().map_err(Fail::operator)?)),
        gate: Arc::new(Gate::new(config.limits.polls_per_minute).map_err(|e| Fail::operator(e.to_string()))?),
        store: Arc::new(store),
        checked: watch::Sender::new(false),
        renewing: Default::default(),
        waits: Waits::default(),
        node: Default::default(),
        started: Instant::now(),
        dropped: Default::default(),
        storage_state: Default::default(),
        disk: super::storage::disk,
        config,
    })
}

async fn serve(b: Arc<Bridge>, marker: Marker, signals: &mut Signals) -> Done<()> {
    let socket = socket::Socket::bind(&b.config.socket).await?;
    b.storage();
    log::info("ready")
        .with("version", env!("CARGO_PKG_VERSION"))
        .with("telegram_over", if b.config.tor.is_some() { "tor" } else { "direct" })
        .write();

    let (stop, stopped) = watch::channel(false);
    let handler = b.clone();
    let mut all = std::pin::pin!(async {
        tokio::try_join!(
            telegram_updates(&b, stopped.clone(), Default::default()),
            submits(&b, stopped.clone()),
            answers(&b, stopped.clone()),
            marker.follow(&b.store, stopped.clone()),
            socket.serve(b.owner(), stopped.clone(), move |r| handler.clone().answer(r)),
        )
        .map(|_| ())
    });
    let ended = tokio::select! {
        ended = &mut all => ended.map_err(Fail::from),
        () = signals.ended() => {
            log::info("stopping").write();
            stop.send_replace(true);
            match tokio::time::timeout(STOP_MAX, &mut all).await {
                Ok(ended) => ended.map_err(Fail::from),
                Err(_) => Err(Fail::new("not stopped in time")),
            }
        }
    };
    ended?;
    marker.update(&b.store)?;
    log::info("stopped").write();
    Ok(())
}

/// Nothing is polled before Telegram has said that the token is this bot's. A renewed one is
/// checked already: what was asked with the old one no longer counts.
async fn telegram_updates(
    b: &Bridge, mut stop: watch::Receiver<bool>, pace: telegram::Pace,
) -> Result<(), store::Error> {
    let mut pause = Duration::from_secs(1);
    let mut renewed = b.checked.subscribe();
    loop {
        let me = async {
            tokio::select! {
                biased;
                Ok(_) = renewed.wait_for(|checked| *checked) => None,
                me = b.telegram.get_me() => Some(me),
            }
        };
        let Some(me) = unless(&mut stop, me).await else { return Ok(()) };
        let error = match me {
            None => break,
            Some(Ok(me)) if b.store.bot()?.is_some_and(|bot| bot.id == me.id.0) => {
                if let Some(name) = check::name(&me) {
                    b.store.set_bot_name(&name)?;
                }
                b.checked.send_replace(true);
                log::info("bot_checked").write();
                break;
            }
            Some(Ok(_)) => return Err(store::Error::OtherBot),
            Some(Err(e)) => e,
        };
        let refused = matches!(error, telegram::Error::BadToken);
        if let telegram::Error::RetryAfter(told) = error {
            pause = told.min(Duration::from_secs(3600));
        }
        let line = if refused { log::alert("bot_not_checked") } else { log::warn("bot_not_checked") };
        line.with("error", &error).with("retry_s", pause.as_secs()).write();
        b.waits.telegram("bot_check", &error, pause);
        let pause_or_renewal = async {
            tokio::select! {
                Ok(_) = renewed.wait_for(|checked| *checked) => {}
                () = tokio::time::sleep(pause) => {}
            }
        };
        if unless(&mut stop, pause_or_renewal).await.is_none() {
            return Ok(());
        }
        pause = (pause * 2).min(Duration::from_secs(60));
    }
    b.waits.clear("bot_check");
    let poller = telegram::Poller::new(b.telegram.clone(), b.store.clone(), pace);
    let report = |e: telegram::Event| {
        log::updates(&e).write();
        match &e {
            telegram::Event::Failed { error, pause } => b.waits.telegram("updates", error, *pause),
            telegram::Event::Stuck { pause, .. } => b.waits.telegram("updates", "telegram: unreadable updates", *pause),
            telegram::Event::Batch { result, .. } => {
                let dropped = result.dropped.iter().map(|d| d.count).sum();
                b.dropped.fetch_add(dropped, std::sync::atomic::Ordering::Relaxed);
                b.waits.clear("updates");
            }
            telegram::Event::Back => b.waits.clear("updates"),
        }
    };
    poller.run(stop, || b.storage().reason.is_none(), report).await
}

async fn submits(b: &Bridge, stop: watch::Receiver<bool>) -> Result<(), store::Error> {
    let submitter =
        Submitter::new(b.door.clone(), b.store.clone(), b.gate.clone(), b.config.limits, submit::Pace::default());
    let report = |e: submit::Event| {
        log::submit(&e).write();
        match &e {
            submit::Event::Failed { call: submit::Call::Submit, error, pause } => b.waits.door("submit", error, *pause),
            submit::Event::Failed { call: submit::Call::Status, error, pause } => b.waits.door("status", error, *pause),
            submit::Event::Taken { .. } => b.waits.clear("submit"),
            _ => {}
        }
    };
    submitter.run(stop, report).await
}

async fn answers(b: &Bridge, stop: watch::Receiver<bool>) -> Result<(), store::Error> {
    let answers = Answers::new(
        b.door.clone(),
        b.telegram.clone(),
        b.store.clone(),
        b.gate.clone(),
        answers::Pace::default(),
    )
    .once(b.checked.subscribe());
    let report = |e: answers::Event| {
        log::answers(&e).write();
        match &e {
            answers::Event::DoorFailed { call, error, pause } => b.waits.door(log::call_name(*call), error, *pause),
            answers::Event::NotSent { error, pause } => b.waits.telegram("send", error, *pause),
            answers::Event::Sent { .. } => b.waits.clear("send"),
            _ => {}
        }
    };
    answers.run(stop, report).await
}

#[cfg(test)]
mod tests;
