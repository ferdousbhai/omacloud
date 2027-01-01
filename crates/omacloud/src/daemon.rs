//! The background sync (`omacloud watch`, which systemd runs): it syncs on
//! each change to the folders and each poll, keeps to the storage's quota,
//! and restarts into a new binary, settings or bucket key.

use super::*;

/// How long a computer whose key is refused waits before asking again: it may
/// come back, but it isn't worth a request every poll.
const REFUSED_WAIT: Duration = Duration::from_secs(300);

/// How long to keep an opened repository index warm across burst pushes
/// before dropping it and trimming idle allocator arenas.
const REPO_IDLE_TRIM: Duration = Duration::from_secs(90);

/// How often the daemon refreshes its runtime `status-cache.json` snapshot
/// when nothing else moved (piggybacking on existing 30s bar-beat wakeups).
const STATUS_CACHE_REFRESH: Duration = Duration::from_secs(45);

struct StatusCacheGuard(PathBuf);

impl Drop for StatusCacheGuard {
    fn drop(&mut self) {
        _ = fs::remove_file(&self.0);
    }
}

/// Why the daemon stopped.
pub(super) enum Ended {
    /// Stopped cleanly on SIGINT/SIGTERM (e.g. `systemctl --user stop`).
    Interrupted,
    /// Removed from the account, or the account can't be verified.
    Stopped,
    /// The package replaced the binary, or settings sync or the bucket's key
    /// changed: restart into the new one.
    Upgraded,
}

/// Acquire a non-blocking exclusive lock so only one `watch` daemon runs per
/// config. Held until the returned `File` is dropped.
fn acquire_watch_lock(paths: &Paths) -> Result<fs::File> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    create_private_dir(&paths.data)?;
    let lock_path = paths.data.join("watch.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    // SAFETY: flock on a valid open file descriptor
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(
                fail::usage("another omacloud watch daemon is already running for this config")
                    .hint("Try: omacloud status  (or `systemctl --user status omacloud`)")
                    .into(),
            );
        }
        return Err(err).with_context(|| format!("locking {}", lock_path.display()));
    }
    Ok(file)
}

/// Whether a `watch` daemon runs for this config now: it holds [`acquire_watch_lock`]'s lock while it does.
pub(super) fn daemon_running(paths: &Paths) -> bool {
    use std::os::fd::AsRawFd as _;
    let Ok(file) = fs::File::open(paths.data.join("watch.lock")) else {
        return false;
    };
    // SAFETY: flock on a valid open file descriptor; closing the file lets go of a lock taken here
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

/// Exit status to be restarted (an upgrade, a changed config): a failure to
/// the unit, so `Restart=` starts it again (2 is the status it doesn't
/// restart).
pub(super) const UPGRADED: i32 = 75;

/// Keep the folders in sync, until sync must stop or an upgrade replaced
/// this binary.
pub(super) fn watch(paths: &Paths, config: &Config, poll: Duration) -> Result<Ended> {
    let _watch_lock = acquire_watch_lock(paths)?;
    power::be_nice();
    keep_memory_small();
    let mut engine = engine(paths, config)?;
    let exe = Exe::running();
    let mut refused_at: Option<Instant> = None;
    // a path changed, or `None`: events were lost, look at everything
    let (files, rx) = mpsc::channel();
    let bell_wake = files.clone();
    let sig_wake = files.clone();
    let stop_signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = stop_signal.clone();
    std::thread::spawn(move || {
        // sigtimedwait returns as the signal comes; the hour only bounds each wait
        while !signals::signalled(Duration::from_secs(3600)) {}
        stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        _ = sig_wake.send(Some(Vec::new()));
    });
    // changes only: a file or folder opened or read changes nothing, and asked for those too,
    // inotify wakes this daemon for every read on the computer, its own looks included
    let watcher = notify::RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| {
            _ = files.send(match res {
                Ok(event) if !event.need_rescan() => Some(event.paths),
                Ok(_) => None,
                Err(e) => {
                    warn!("watching files: {e}");
                    None
                }
            });
        },
        notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
    )?;
    let mut watches = Watches::new(watcher);
    // another computer that pushed rings this one, over Tailscale or the
    // local network: it looks at once instead of at the next poll
    let version = |e: &Engine| e.state().base.as_ref().map_or(0, |b| b.seq);
    let password = |e: &Engine| {
        e.state()
            .secret
            .as_ref()
            .map(|(_, s)| s.password.clone())
            .unwrap_or_default()
    };
    let doorbell = doorbell::port(paths.is_default()).and_then(|port| {
        doorbell::Doorbell::start(
            port,
            password(&engine),
            engine.device_key(),
            version(&engine),
            move || {
                // an empty change: wakes the loop, which asks the bell why
                _ = bell_wake.send(Some(Vec::new()));
            },
        )
        .map_err(|e| info!("no doorbell: {e}"))
        .ok()
    });
    // how long to wait between looks: twice a day when every other computer
    // rings this one; otherwise the poll while anything moved in the last ten
    // minutes, then a minute, then fifteen, as an idle computer needn't ask
    // the storage every few seconds
    let mut active_at = Instant::now();
    let wait = |active_at: Instant, all_heard: bool| {
        // every other computer rings this one, and its greetings carry its
        // newest version: polling only guards against a write none of them
        // made, and waking from sleep looks too
        if all_heard {
            return poll.max(Duration::from_secs(12 * 3600));
        }
        match active_at.elapsed().as_secs() {
            0..600 => poll,
            600..1800 => poll.max(Duration::from_secs(60)),
            _ => poll.max(Duration::from_secs(900)),
        }
    };
    // the full sync: every ten minutes, backing off with the polling to an
    // hour, or twice a day when every other computer rings this one
    let full_every = |wait: Duration, all_heard: bool| {
        if all_heard {
            wait
        } else {
            FULL_SYNC.max(wait * 6).min(Duration::from_secs(3600))
        }
    };
    let all_heard = |engine: &Engine, bell: Option<&doorbell::Doorbell>| {
        let members = engine.state().devices.members();
        let me = engine.device_key();
        let others = members.valid.keys().filter(|k| k.as_str() != me).count();
        bell.is_some_and(|b| others > 0 && b.heard(members.valid.keys().map(String::as_str)) >= others)
    };
    // waking from sleep counts as activity: the wall clock jumps, the
    // monotonic one doesn't
    let mut clocks = (Instant::now(), std::time::SystemTime::now());
    let mut hearing = false;
    info!("watching {}", config.folder.display());

    // wait for a second of quiet before pushing, but no longer than ten
    let (quiet, longest) = (Duration::from_secs(1), Duration::from_secs(10));
    // and a folder that never goes quiet goes up in batches
    let mut pace = Pace::new(Instant::now());
    let pace_file = paths.data.join("pace.json");
    pace.load(&pace_file);
    // storage at Omacloud that's full, on the plan it's on: asked hourly, and
    // pushes wait for room
    let (mut over, mut plan_name, mut short, mut last_quota) = (false, String::from("free"), false, 0u64);
    let (mut quota_at, mut adding): (Option<Instant>, bool) = (None, false);
    // none until the daemon finds one: what was noted before is over
    let mut last_noisy: Vec<omacloud_core::Noisy> = Vec::new();
    _ = fs::remove_file(paths.noisy());
    let (mut paused, mut waiting) = (false, false);
    let mut packages_at: Option<Instant> = None;
    let mut tidied_at: Option<Instant> = None;
    let mut alerts = config
        .notifications
        .then(|| alerts::Alerts::new((!paths.is_default()).then_some(paths.config.as_path())));
    let mut uploads = uploads::Uploads::new(&config.repo, poll);
    let mut bar = bar::Bar::new(&paths.data, paths.is_default());
    let _status_cache_guard = StatusCacheGuard(paths.status_cache());
    let mut status_cache_at: Option<Instant> = None;
    let mut status_cache_dirty = true;
    engine.set_progress(Some(bar.progress_callback()));
    let mut storage_info: Option<bar::BarStorage> = paths
        .hosted()
        .exists()
        .then(|| fs::read(paths.storage_standing()).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .map(|v| bar::BarStorage {
            used: v["used"].as_u64().unwrap_or(0),
            quota: v["quota"].as_u64().unwrap_or(0),
            plan: v["plan"].as_str().unwrap_or("free").to_string(),
        });
    let mut recent: std::collections::VecDeque<bar::BarRecent> = std::collections::VecDeque::with_capacity(6);
    // in Omarchy's bar from the first run on, as its other sync shows there;
    // once only, so taking it out stays taken out. One that failed isn't
    // decided: the shell may not have been up yet, and the next start asks
    if paths.is_default() && !paths.bar_decided().exists() {
        match bar::show(&Paths::config_home()) {
            Ok(()) => {
                _ = fs::write(paths.bar_decided(), "");
                info!("Omacloud is in the bar; `omacloud bar off` takes it out");
            }
            Err(e) => info!("not in the bar: {e:#}"),
        }
    }
    let stamp = |p: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(p).ok().map(|m| (m.modified().ok(), m.len(), m.ino()))
    };
    let config_mtime = || stamp(&paths.config);
    let ignore_mtime = || stamp(&paths.ignore());
    let mut config_seen = config_mtime();
    let mut ignore_seen = ignore_mtime();
    let mut current_folders = config.folders.clone();
    let (mut seen_marker, mut full_at, mut folders_changed) = (None, None, false);
    // the change marker, looked at no more than once a poll: a browser's
    // files wake this loop every second or two, and need no storage request
    let (mut marker_at, mut last_marker): (Option<Instant>, Option<String>) = (None, None);
    // when everything was last looked over, whether or not that sync went
    // through: a sync that keeps failing mustn't walk every file each poll
    let mut rescan_at: Option<Instant> = None;
    let mut requests_at: Option<Instant> = None;
    let mut requests_marker: Option<String> = None;
    let mut uploads_marker: Option<String> = None;
    let mut pending_requests: usize = 0;
    let mut manual_paused = false;
    let mut last_ok = false;
    loop {
        if stop_signal.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(Ended::Interrupted);
        }
        let (mono, wall) = (clocks.0.elapsed(), clocks.1.elapsed().unwrap_or_default());
        clocks = (Instant::now(), std::time::SystemTime::now());
        let slept = wall > mono + Duration::from_secs(30);
        if slept || doorbell.as_ref().is_some_and(|b| b.was_rung()) {
            if slept {
                info!("awake again: looking for changes");
                if let Some(u) = uploads.as_mut() {
                    u.wake();
                }
            }
            marker_at = None;
            active_at = Instant::now();
        }
        // the config was edited: folders are followed as they are; settings
        // sync, limits, notifications, or a new bucket key restarts into it
        // (exit 75, as for an upgrade, which the unit restarts)
        let now = config_mtime();
        if now != config_seen {
            config_seen = now;
            let c = load(paths).context("reading the edited config")?;
            if c.settings != config.settings
                || c.settings_skip != config.settings_skip
                || c.settings_files != config.settings_files
                || c.repo != config.repo
                || c.limits != config.limits
                || c.notifications != config.notifications
                || c.keep_days != config.keep_days
                || c.device != config.device
                || c.folder != config.folder
                || c.coordinator != config.coordinator
                || c.coordination_bucket != config.coordination_bucket
            {
                info!("config changed; restarting into it");
                bar.keep();
                return Ok(Ended::Upgraded);
            }
            if c.folders != current_folders {
                current_folders = c.folders.clone();
                info!("folder choice changed");
                let choice = c.folders;
                engine.set_folders(choice.add, choice.skip, choice.exclude, choice.include_held);
                folders_changed = true;
                status_cache_dirty = true;
            }
        }
        // user ignore rules edited: reload without restarting
        let now_ignore = ignore_mtime();
        if now_ignore != ignore_seen {
            ignore_seen = now_ignore;
            let rules = match fs::read_to_string(paths.ignore()) {
                Ok(text) => text.lines().map(str::to_string).collect(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                // no rules would sync what they leave out: stop, as a start would
                Err(err) => {
                    bar.say_sticky(bar::Standing::Attention, "stopped: can't read the ignore rules");
                    return Err(err).context("reading ignore rules");
                }
            };
            info!("ignore rules changed");
            engine.set_ignore_rules(rules);
            engine.request_rescan();
        }
        bar.beat();
        // between syncs: an upgrade restarts into the new binary
        if exe.as_ref().is_some_and(Exe::replaced) {
            info!("omacloud was upgraded; restarting into the new version");
            bar.keep();
            return Ok(Ended::Upgraded);
        }
        // the folders of home that sync, never all of home. Folders appear as
        // the account adds them, and one deleted and made again is watched
        // again
        let mut wanted: Vec<(PathBuf, RecursiveMode)> = engine
            .synced_folders()
            .into_iter()
            .map(|d| (d, RecursiveMode::Recursive))
            .collect();
        // settings live in a few directories under home; watch just those
        wanted.extend(engine.settings_watch_dirs().into_iter().map(|(d, deep)| {
            let mode = if deep {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            (d, mode)
        }));
        // and the config and data dir, so choices and pause/resume take effect immediately
        if let Some(dir) = paths.config.parent().filter(|d| !d.as_os_str().is_empty()) {
            wanted.push((dir.to_path_buf(), RecursiveMode::NonRecursive));
        }
        if paths.data.is_dir() {
            wanted.push((paths.data.clone(), RecursiveMode::NonRecursive));
        }
        if watches.follow(&wanted) {
            // what changed before the watch began went unseen
            engine.request_rescan();
        }
        // changes noticed while paused stay pending and go out on resume
        let now_manual = paths.paused().exists();
        if now_manual != manual_paused {
            manual_paused = now_manual;
            info!("{} sync", if manual_paused { "pausing" } else { "resuming" });
        }
        let battery_pause = power::should_pause(power::battery(), config.limits.pause_on_battery_below);
        if battery_pause != paused {
            paused = battery_pause;
            info!("{} sync (battery)", if paused { "pausing" } else { "resuming" });
        }
        let any_paused = manual_paused || paused;
        if manual_paused {
            bar.say(bar::Standing::Paused, "paused");
        } else if paused {
            bar.say(bar::Standing::Paused, "paused on battery");
        }
        // the package list, at start and hourly; and any web link left
        // open past its minutes (the app that showed it was killed)
        if packages_due(any_paused, packages_at) {
            if config.repo.supports_web_link()
                && let Err(e) = Links::beside(&config.repo).and_then(|links| links.clear_older(2 * WEB_LINK_VALID))
            {
                warn!("closing old web links: {e:#}");
            }
            record_packages(paths, config, &mut engine, true);
            _ = record_choices(paths, config, &mut engine, None);
            packages_at = Some(Instant::now());
        }
        // how full storage at Omacloud is: asked hourly, every ten minutes while
        // adding, every five minutes while full, and every fifteen seconds right
        // after `omacloud plan` so a new subscription takes effect right away
        let expecting_upgrade = !any_paused && expecting_upgrade(paths);
        let quota_every = quota_interval(expecting_upgrade, over, short, adding);
        let hosted = paths.hosted().exists();
        let hosted_plan = if hosted && !any_paused {
            plan::Plan::read(&paths.subscription())
        } else {
            None
        };
        if let Some(plan) = hosted_plan
            && take_quota_turn(any_paused, hosted, true, &mut quota_at, &mut adding, quota_every)
        {
            match plan.storage_standing() {
                Ok(said) => {
                    let (used, quota) = (
                        said["used"].as_f64().unwrap_or(0.0),
                        said["quota"].as_f64().unwrap_or(0.0),
                    );
                    let quota_u64 = quota.max(0.0) as u64;
                    let new_plan = said["plan"].as_str().unwrap_or("free").to_string();
                    let grew = last_quota > 0 && quota_u64 > last_quota;
                    if expecting_upgrade && (new_plan != "free" || grew) {
                        _ = fs::write(paths.subscribing(), "");
                    }
                    plan_name = new_plan;
                    last_quota = quota_u64;
                    // for `status`, which asks the site nothing
                    let used_u64 = used.max(0.0) as u64;
                    storage_info = Some(bar::BarStorage {
                        used: used_u64,
                        quota: quota_u64,
                        plan: plan_name.clone(),
                    });
                    if let Err(e) = save_storage_standing(paths, used_u64, quota_u64, &plan_name) {
                        debug!("noting how full the storage is: {e:#}");
                    }
                    // what this computer adds stops short of the quota
                    engine.set_room((quota > 0.0).then(|| (quota - used).max(0.0) as u64));
                    if grew {
                        short = false;
                        rescan_at = None;
                        full_at = None;
                    }
                    // the key, for a computer whose key is taken back, if no computer left it
                    if said["record"].is_null()
                        && let Some(key) = bucket_key_of(config)
                        && let Err(e) = leave_key(&plan, &engine, &key)
                    {
                        debug!("leaving the storage's key with the site: {e:#}");
                    }
                    let now = quota > 0.0 && used >= quota;
                    if now != over {
                        over = now;
                        if over {
                            warn!(
                                "the storage at Omacloud is full ({} of {}): changes made here wait; others' still \
                                 come in. {}",
                                gigabytes(used),
                                gigabytes(quota),
                                more_room(&plan_name)
                            );
                            if let Some(a) = alerts.as_mut() {
                                a.storage_full(&plan_name);
                            }
                        } else {
                            info!("the storage at Omacloud has room again");
                            if let Some(a) = alerts.as_mut() {
                                a.storage_has_room();
                            }
                        }
                    } else if grew && let Some(a) = alerts.as_mut() {
                        a.storage_has_room();
                    }
                }
                Err(e) => debug!("asking how full the storage is: {e:#}"),
            }
        }
        // whether every other computer rings this one, once a pass
        let heard = all_heard(&engine, doorbell.as_ref());
        if heard != hearing {
            hearing = heard;
            info!(
                "{}",
                if heard {
                    "every other computer rings this one: looking at the storage twice a day"
                } else {
                    "not every other computer rings this one: looking at the storage as usual"
                }
            );
        }
        // idle: one look at the change marker instead of a sync, with a full
        // sync now and then in case a write didn't mark itself
        let refused = refused_at.is_some_and(|t: Instant| t.elapsed() < REFUSED_WAIT);
        let marker = if any_paused || refused {
            None
        } else if marker_at.is_some_and(|t| t.elapsed() < wait(active_at, heard)) {
            last_marker.clone()
        } else {
            marker_at = Some(Instant::now());
            last_marker = engine.remote_marker().ok().flatten();
            last_marker.clone()
        };
        // apps that wrote files: a cheap local look, at most once a minute
        engine.look_at_apps();
        let full_interval = full_every(wait(active_at, heard), heard);
        let full_due = full_at.is_none_or(|t: Instant| t.elapsed() >= full_interval);
        let requests_changed = marker.is_some() && marker != requests_marker;
        let uploads_changed = marker.is_some() && uploads_marker.is_some() && marker != uploads_marker;
        let idle = !engine.has_pending()
            && !folders_changed
            && marker.is_some()
            && marker == seen_marker
            // and the full sync backs off with the polling
            && !full_due;
        // changes that keep coming wait for their turn, unless there's
        // news to bring in anyway
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut moved = false;
        let paced = pace.saw(Instant::now(), wall, version(&engine), &mut moved);
        if moved {
            pace.save(&pace_file);
        }
        if let Some(every) = paced {
            info!(
                "pushing changes that keep coming every {} minutes: {}",
                every.as_secs() / 60,
                if every > Pace::EVERY {
                    "the account made hundreds of versions today"
                } else {
                    "the day's versions are few again"
                }
            );
        }
        // noisy files whose turn came go up with the rest
        _ = engine.noisy_due();
        let turn = if over || short {
            Some(Duration::from_secs(3600))
        } else {
            pace.wait(Instant::now())
        };
        let held = turn.filter(|_| {
            engine.has_pending() && !folders_changed && marker.is_some() && marker == seen_marker && full_at.is_some()
        });
        if !any_paused && !refused && !idle && held.is_none() {
            // a sync for a folder chosen spends no turn: a person choosing isn't a folder that keeps changing
            let chosen = std::mem::take(&mut folders_changed);
            // now and then, look at everything: a watcher can miss changes
            if rescan_at.is_none_or(|t| t.elapsed() >= FULL_SYNC) {
                engine.request_rescan();
                rescan_at = Some(Instant::now());
            }
            // a look that finds nothing is over at once: not worth a flicker
            if engine.has_pending() || marker != seen_marker {
                bar.say(bar::Standing::Syncing, "syncing");
            }
            let mut moved = omacloud_core::Stats::default();
            let synced = run_sync(
                &mut engine,
                &mut waiting,
                alerts.as_mut(),
                &mut moved,
                paths.hosted().exists(),
            );
            if moved != omacloud_core::Stats::default() || marker != seen_marker {
                active_at = Instant::now();
            }
            if moved != omacloud_core::Stats::default() || chosen {
                status_cache_dirty = true;
            }
            if moved.pushed > 0 {
                if !chosen {
                    pace.spend(Instant::now());
                }
                adding = true;
            }
            if let Some(bell) = &doorbell {
                bell.set_secret(password(&engine));
                bell.set_latest(version(&engine));
                if moved.pushed > 0 {
                    bell.ring();
                }
                let valid = engine.state().devices.members().valid;
                let published = engine
                    .choices()
                    .into_iter()
                    .filter(|(k, _)| valid.contains_key(k))
                    .filter_map(|(_, c)| c["doorbell"].as_str()?.parse().ok())
                    .collect();
                bell.set_published(published);
            }
            // what changed here, too much for the room left, waits for more
            if engine.short_of_room() != short {
                short = engine.short_of_room();
                if short && !over {
                    warn!(
                        "what changed here doesn't fit in the room left in the storage at Omacloud: it waits; \
                         others' changes still come in. {}",
                        more_room(&plan_name)
                    );
                    if let Some(a) = alerts.as_mut() {
                        a.storage_full(&plan_name);
                    }
                } else if !short
                    && !over
                    && let Some(a) = alerts.as_mut()
                {
                    a.storage_has_room();
                }
            }
            let has_held = !engine.held_settings().is_empty();
            last_ok = matches!(synced, Synced::Ok);
            match &synced {
                Synced::Ok if pending_requests > 0 => bar.say(bar::Standing::Attention, "a computer is asking to join"),
                Synced::Ok if has_held => bar.say(
                    bar::Standing::Attention,
                    "a setting changed on two computers: choose one",
                ),
                Synced::Ok if over || short => bar.say(bar::Standing::Attention, "storage is full: changes here wait"),
                Synced::Ok => bar.say(bar::Standing::Synced, "up to date"),
                Synced::Incomplete => bar.say(bar::Standing::Syncing, "syncing"),
                Synced::Failed if waiting => {
                    bar.say(bar::Standing::Attention, "waiting to be approved on another computer");
                }
                Synced::Failed => bar.say(bar::Standing::Attention, "couldn't sync, trying again"),
                Synced::Refused => bar.say(bar::Standing::Attention, "your storage refused this computer's key"),
                Synced::Stop(StopReason::Revoked) => {
                    bar.say_sticky(bar::Standing::Attention, "stopped: open Omacloud to see why");
                }
                Synced::Stop(StopReason::Unverified) => {
                    bar.say_sticky(bar::Standing::Attention, "stopped: verification failed");
                }
            }
            if matches!(synced, Synced::Ok | Synced::Incomplete) {
                if let Some(arrived) = engine.take_arrived() {
                    let now_ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    for rel in arrived.files.iter().rev().take(5) {
                        let full = config.folder.join(rel);
                        let folder = full.parent().unwrap_or(&config.folder).to_string_lossy().into_owned();
                        let path = rel.to_string_lossy().into_owned();
                        recent.retain(|r| r.path != path);
                        recent.push_front(bar::BarRecent {
                            path,
                            folder,
                            from: arrived.from.clone(),
                            at: now_ts,
                        });
                        while recent.len() > 5 {
                            recent.pop_back();
                        }
                    }
                    if let Some(a) = alerts.as_ref() {
                        a.arrived(&config.folder, &arrived);
                    }
                }
                // a file found noisy: told once, to the person and, through
                // the notification, to their agent
                for n in engine.take_newly_noisy() {
                    if let Some(a) = alerts.as_ref() {
                        a.noisy(&n);
                    }
                }
            }
            match synced {
                Synced::Stop(_) => {
                    // what it says stays after this ends (say_sticky already sets keep_on_drop)
                    return Ok(Ended::Stopped);
                }
                Synced::Ok => {
                    // the marker as this sync left it, or else as read
                    // before syncing: anything written since moves it
                    // again, and this computer's own news isn't news to it
                    seen_marker = match engine.take_own_marker() {
                        Some(own) => {
                            last_marker = Some(own.clone());
                            // Our own push bumped `changed`: don't treat it as a remote request or browser upload.
                            if !requests_changed {
                                requests_marker = Some(own.clone());
                            }
                            if !uploads_changed && uploads_marker.is_some() {
                                uploads_marker = Some(own.clone());
                            }
                            Some(own)
                        }
                        None => marker.clone(),
                    };
                    full_at = Some(Instant::now());
                    // daily: versions past the window go (one computer of
                    // the account does it)
                    if tidied_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(24 * 3600)) {
                        tidied_at = Some(Instant::now());
                        if let Err(e) = engine.tidy(config.versions_kept()) {
                            warn!("letting old versions go: {e:#}");
                        }
                        give_back_memory();
                    }
                }
                Synced::Incomplete | Synced::Failed => seen_marker = None,
                Synced::Refused => {
                    seen_marker = None;
                    refused_at = Some(Instant::now());
                    // storage at Omacloud took it back: the account's newest key, and restart into it
                    if paths.hosted().exists() {
                        match regain_hosted_key(paths, &engine) {
                            Ok(true) => {
                                bar.keep();
                                return Ok(Ended::Upgraded);
                            }
                            Ok(false) => {}
                            Err(e) => warn!("getting a key to the storage again: {e:#}"),
                        }
                    }
                }
            }
            // the account's new bucket key: saved, restart immediately into it. A
            // key just refused can't read one
            if refused_at.is_none_or(|t: Instant| t.elapsed() >= REFUSED_WAIT) {
                match follow_bucket_key(paths, &mut engine) {
                    Ok(true) => {
                        bar.keep();
                        return Ok(Ended::Upgraded);
                    }
                    Ok(false) => {
                        if let Err(e) = retire_old_token(paths, &mut engine) {
                            warn!("retiring the old token: {e:#}");
                        }
                    }
                    Err(e) => warn!("checking for a new bucket key: {e:#}"),
                }
            }
            // Keep `repo` warm briefly across burst pushes; only trim once idle.
        }
        if any_paused || refused {
            if engine.repo_idle_for().is_some() {
                engine.close_repo();
                give_back_memory();
            }
        } else if engine.trim_idle_repo(REPO_IDLE_TRIM) {
            give_back_memory();
        }
        // check join requests on `changed` movement or periodic full sync (and held settings locally)
        if !any_paused && !refused {
            let requests_every = if marker.is_none() && !config.repo.is_remote() {
                FULL_SYNC
            } else {
                full_interval
            };
            let requests_due = requests_changed || requests_at.is_none_or(|t| t.elapsed() >= requests_every);
            let polled_requests = if requests_due {
                requests_at = Some(Instant::now());
                if last_marker.is_some() {
                    requests_marker = last_marker.clone();
                }
                engine.requests().ok()
            } else {
                None
            };
            if let Some(reqs) = &polled_requests {
                let now_count = reqs.len();
                if now_count != pending_requests {
                    pending_requests = now_count;
                    if last_ok {
                        let has_held = !engine.held_settings().is_empty();
                        if pending_requests > 0 {
                            bar.say(bar::Standing::Attention, "a computer is asking to join");
                        } else if has_held {
                            bar.say(
                                bar::Standing::Attention,
                                "a setting changed on two computers: choose one",
                            );
                        } else if over || short {
                            bar.say(bar::Standing::Attention, "storage is full: changes here wait");
                        } else {
                            bar.say(bar::Standing::Synced, "up to date");
                        }
                    }
                }
            }
            if let Some(a) = alerts.as_mut() {
                a.check(&mut engine, polled_requests.as_deref());
            }
        }
        // what a browser uploaded: saved here, for the next sync to carry
        if let (Some(u), false) = (uploads.as_mut(), any_paused || refused) {
            if uploads_changed {
                u.wake();
            }
            if last_marker.is_some() {
                uploads_marker = last_marker.clone();
            }
            let names: Vec<String> = engine.folder_list().into_iter().map(|(name, _)| name).collect();
            let taken = u.take_in(&mut engine, &config.folder, &names);
            if !taken.is_empty() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                for rel in &taken {
                    let full = config.folder.join(rel);
                    let folder = full.parent().unwrap_or(&config.folder).to_string_lossy().into_owned();
                    let path = rel.to_string_lossy().into_owned();
                    recent.retain(|r| r.path != path);
                    recent.push_front(bar::BarRecent {
                        path,
                        folder,
                        from: "your browser".to_string(),
                        at: now,
                    });
                    while recent.len() > 5 {
                        _ = recent.pop_back();
                    }
                }
                _ = engine.notice(taken.iter().map(|r| config.folder.join(r)));
                if let Some(a) = alerts.as_ref() {
                    a.arrived(
                        &config.folder,
                        &omacloud_core::Arrived {
                            from: "your browser".to_string(),
                            files: taken,
                        },
                    );
                }
            }
        }
        // publish rich status extras to bar.json for the popover and desktop app
        let now_noisy = engine.noisy();
        let paced_until = held.filter(|_| !over && !short).map(|d| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |now| now.as_secs())
                .saturating_add(d.as_secs())
        });
        let synced_at = engine.synced_at();
        bar.set_extras(bar::BarExtras {
            progress: None,
            paced_until,
            requests: pending_requests,
            conflicts: engine.held_settings().len(),
            noisy: now_noisy.len(),
            storage: storage_info.clone(),
            synced_at: (synced_at > 0).then_some(synced_at),
            recent: recent.iter().cloned().collect(),
        });
        // publish lightweight runtime status snapshot so `omacloud status --json`
        // skips 15k-entry conflict walks & Chromium/Wi-Fi scans while the daemon runs
        if status_cache_dirty || status_cache_at.is_none_or(|t| t.elapsed() >= STATUS_CACHE_REFRESH) {
            write_status_cache(paths, config, &engine);
            status_cache_at = Some(Instant::now());
            status_cache_dirty = false;
        }
        // a folder made in home: offer to sync it, once
        if let Some(a) = alerts.as_mut() {
            let synced: Vec<String> = engine
                .folder_list()
                .into_iter()
                .flat_map(|(name, path)| {
                    let local = path.file_name().and_then(|n| n.to_str()).map(str::to_string);
                    std::iter::once(name).chain(local)
                })
                .collect();
            a.new_folders(&config.folder, &paths.data, &home_folders(&config.folder), &synced);
        }
        let until = held.map_or(wait(active_at, heard), |turn| turn.min(wait(active_at, heard)));
        let until = engine
            .next_noisy_due()
            .map_or(until, |due| due.max(Duration::from_secs(1)).min(until));
        let until = engine.repo_idle_for().map_or(until, |idle| {
            REPO_IDLE_TRIM
                .saturating_sub(idle)
                .max(Duration::from_secs(1))
                .min(until)
        });
        // wake at least once a bar beat, for the beat itself and the rest the loop looks at
        // (uploads, new folders, config and ignore reloads, the battery, an upgrade)
        let until = until.min(bar::AGAIN);
        let until = uploads.as_ref().map_or(until, |u| until.min(u.next_wait()));
        let until = if expecting_upgrade {
            until.min(Duration::from_secs(15))
        } else {
            until
        };
        // what `status` shows of them, when it changed
        if now_noisy != last_noisy {
            match serde_json::to_vec(&now_noisy) {
                Ok(bytes) => _ = fs::write(paths.noisy(), bytes),
                Err(e) => debug!("noting the noisy files: {e}"),
            }
            last_noisy = now_noisy;
        }
        let mut notice = |changed: Option<Vec<PathBuf>>| match changed {
            // what matters is pending now; the rest needs nothing
            Some(paths) => _ = engine.notice(paths),
            None => engine.request_rescan(),
        };
        match rx.recv_timeout(until) {
            Ok(changed) => {
                if stop_signal.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(Ended::Interrupted);
                }
                // the doorbell's empty wake isn't a change here
                if changed.as_ref().is_none_or(|c| !c.is_empty()) {
                    active_at = Instant::now();
                }
                notice(changed);
                let first = Instant::now();
                loop {
                    if stop_signal.load(std::sync::atomic::Ordering::SeqCst) {
                        return Ok(Ended::Interrupted);
                    }
                    match rx.recv_timeout(quiet) {
                        Ok(more) => {
                            notice(more);
                            if first.elapsed() >= longest {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn packages_due(any_paused: bool, packages_at: Option<Instant>) -> bool {
    !any_paused && packages_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600))
}

fn quota_interval(expecting_upgrade: bool, over: bool, short: bool, adding: bool) -> Duration {
    if expecting_upgrade {
        Duration::from_secs(15)
    } else if over || short {
        Duration::from_secs(300)
    } else if adding {
        Duration::from_secs(600)
    } else {
        Duration::from_secs(3600)
    }
}

/// Returns `true` and advances `quota_at` / clears `adding` only when unpaused,
/// hosted storage and its subscription key are present, and the interval has elapsed.
fn take_quota_turn(
    any_paused: bool,
    hosted: bool,
    has_plan: bool,
    quota_at: &mut Option<Instant>,
    adding: &mut bool,
    quota_every: Duration,
) -> bool {
    if any_paused || !hosted || !has_plan {
        return false;
    }
    if quota_at.is_none_or(|t| t.elapsed() >= quota_every) {
        *quota_at = Some(Instant::now());
        *adding = false;
        true
    } else {
        false
    }
}

/// True for 15 minutes after `omacloud plan` wrote `"upgrading"` for a
/// hosted account, so the daemon picks up the Stripe checkout right away.
fn expecting_upgrade(paths: &Paths) -> bool {
    if !paths.hosted().exists() {
        return false;
    }
    let path = paths.subscribing();
    fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(900))
        && fs::read_to_string(&path).ok().as_deref() == Some("upgrading")
}

/// Keep glibc's allocator from holding on to what a sync frees. Left to
/// itself it raises its thresholds after each large buffer it frees, up to
/// 32 MB to hand big blocks back and 64 MB of spare at the top of each
/// thread's arena, which `malloc_trim` doesn't reach: a daemon that once
/// pulled twelve big files held over 800 MB while idle. Fixed at glibc's own
/// starting value, blocks over it go back to the system as they're freed.
fn keep_memory_small() {
    #[cfg(target_env = "gnu")]
    // SAFETY: mallopt only changes the allocator's thresholds
    unsafe {
        _ = libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
    }
}

/// Hand what a sync freed back to the system: the free blocks left in each
/// arena, between the ones still in use.
fn give_back_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim only releases memory that is free
    unsafe {
        _ = libc::malloc_trim(0);
    }
}

/// How often a folder that keeps changing is pushed: five pushes at once,
/// and one more every three minutes after. Each push costs the storage a
/// dozen requests and every other computer a sync of its own, so a file
/// written every second (a log, a build) would otherwise be thousands of
/// versions a day that nobody wants.
///
/// And the account has a day's worth, a backstop against something gone
/// wrong (one noisy file is held back on its own: `Engine::noisy`): past
/// 200 versions in a day, from all its computers, a push waits fifteen
/// minutes, and past 400 an hour. An ordinary busy day is a few dozen.
/// Changes made meanwhile aren't lost: they go up together at the next
/// turn. The day's count is kept on disk, so a restart doesn't reset it. The count
/// is the version number's climb as this daemon saw it, which costs no
/// request.
struct Pace {
    turns: f64,
    at: Instant,
    every: Duration,
    /// the account's version number, as it stood at moments (seconds since
    /// the epoch) in the last day
    seen: std::collections::VecDeque<(u64, u64)>,
}

impl Pace {
    const MOST: f64 = 5.0;
    const EVERY: Duration = Duration::from_secs(180);
    const DAY: u64 = 24 * 3600;
    /// versions in a day after which pushes slow, and how far
    const BUSY: [(u64, Duration); 2] = [(400, Duration::from_secs(3600)), (200, Duration::from_secs(900))];

    fn new(now: Instant) -> Self {
        Self {
            turns: Self::MOST,
            at: now,
            every: Self::EVERY,
            seen: std::collections::VecDeque::new(),
        }
    }

    fn earned(&mut self, now: Instant) {
        let more = now.saturating_duration_since(self.at).as_secs_f64() / self.every.as_secs_f64();
        self.turns = (self.turns + more).min(Self::MOST);
        self.at = now;
    }

    /// The day's count as kept at `path`; none if it doesn't read.
    fn load(&mut self, path: &Path) {
        if let Some(seen) = fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            self.seen = seen;
        }
    }

    fn save(&self, path: &Path) {
        if let Ok(bytes) = serde_json::to_vec(&self.seen) {
            _ = fs::write(path, bytes);
        }
    }

    /// The account stands at version `seq` at `wall` (seconds since the
    /// epoch): slow down when the day was busy. Says so when the pace
    /// changes; `moved` says whether the count did, to keep.
    fn saw(&mut self, now: Instant, wall: u64, seq: u64, moved: &mut bool) -> Option<Duration> {
        self.earned(now);
        // a version number lower than before is another account's, or a
        // count gone wrong: begin again from here
        if self.seen.back().is_some_and(|&(_, last)| last > seq) {
            self.seen.clear();
        }
        if self.seen.back().is_none_or(|&(_, last)| last != seq) {
            self.seen.push_back((wall, seq));
            *moved = true;
        }
        // keep one from before the day began, to count from
        while self.seen.len() > 1 && wall.saturating_sub(self.seen[1].0) >= Self::DAY {
            _ = self.seen.pop_front();
        }
        let today = seq.saturating_sub(self.seen.front().map_or(seq, |&(_, first)| first));
        let every = Self::BUSY
            .iter()
            .find(|(most, _)| today >= *most)
            .map_or(Self::EVERY, |&(_, every)| every);
        let changed = every != self.every;
        if every > self.every {
            // the turns saved up were for a quieter day
            self.turns = self.turns.min(1.0);
        }
        self.every = every;
        changed.then_some(every)
    }

    /// How long until a push may go; `None` when one may now.
    fn wait(&mut self, now: Instant) -> Option<Duration> {
        self.earned(now);
        (self.turns < 1.0).then(|| self.every.mul_f64(1.0 - self.turns))
    }

    /// A push went.
    fn spend(&mut self, now: Instant) {
        self.earned(now);
        self.turns = (self.turns - 1.0).max(0.0);
    }
}

/// The directories being watched, each with its identity when the watch
/// began: a directory deleted and made again is a new one, which a watch on
/// the old one doesn't see. Its birth time tells them apart where the inode
/// number is reused.
struct Watches<W> {
    watcher: W,
    dirs: BTreeMap<PathBuf, (u64, u64, Option<std::time::SystemTime>)>,
    /// directories a watch failed on, said once rather than every poll
    failing: std::collections::BTreeSet<PathBuf>,
}

impl<W: Watcher> Watches<W> {
    fn new(watcher: W) -> Self {
        Self {
            watcher,
            dirs: BTreeMap::new(),
            failing: std::collections::BTreeSet::new(),
        }
    }

    /// Watch each of `wanted` that exists, again where it was made anew, and
    /// unwatch any directory no longer in `wanted`.
    /// Returns whether a watch began.
    fn follow(&mut self, wanted: &[(PathBuf, RecursiveMode)]) -> bool {
        use std::os::unix::fs::MetadataExt;
        let wanted_set: std::collections::BTreeSet<&Path> = wanted.iter().map(|(d, _)| d.as_path()).collect();
        let removed: Vec<PathBuf> = self
            .dirs
            .keys()
            .filter(|dir| !wanted_set.contains(dir.as_path()))
            .cloned()
            .collect();
        for dir in removed {
            _ = self.watcher.unwatch(&dir);
            _ = self.dirs.remove(&dir);
        }
        self.failing.retain(|dir| wanted_set.contains(dir.as_path()));
        let mut began = false;
        for (dir, mode) in wanted {
            let now = fs::metadata(dir)
                .ok()
                .filter(fs::Metadata::is_dir)
                .map(|m| (m.dev(), m.ino(), m.created().ok()));
            let was = self.dirs.get(dir).copied();
            if now == was {
                continue;
            }
            if was.is_some() {
                _ = self.watcher.unwatch(dir);
                _ = self.dirs.remove(dir);
            }
            let Some(id) = now else { continue };
            match self.watcher.watch(dir, *mode) {
                Ok(()) => {
                    info!("watching {}", dir.display());
                    _ = self.dirs.insert(dir.clone(), id);
                    _ = self.failing.remove(dir);
                    began = true;
                }
                Err(e) => {
                    if self.failing.insert(dir.clone()) {
                        warn!(
                            "watching {}: {e} (the ten-minute look over everything still finds its changes)",
                            dir.display()
                        );
                    }
                }
            }
        }
        began
    }
}

/// The binary this process runs, to notice a package upgrade replacing it.
pub(super) struct Exe {
    path: PathBuf,
    id: (u64, u64),
}

impl Exe {
    pub(super) fn running() -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let path = fs::read_link("/proc/self/exe").ok()?;
        // the running file itself, even once unlinked
        let m = fs::metadata("/proc/self/exe").ok()?;
        Some(Self {
            path,
            id: (m.dev(), m.ino()),
        })
    }

    /// Whether another file is at the binary's path now: an upgrade. Only
    /// removed is not replaced; there'd be nothing to restart into.
    pub(super) fn replaced(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) != self.id)
    }
}

/// How long an idle device goes without a full sync, change marker or not.
const FULL_SYNC: Duration = Duration::from_secs(600);

/// Why sync stopped until a human looks.
enum StopReason {
    Revoked,
    Unverified,
}

/// What came of a sync.
enum Synced {
    Ok,
    /// Hit the per-sync round cap with local changes still pending: retry on the next turn.
    Incomplete,
    /// Try again at the next check.
    Failed,
    /// The storage refuses this computer's key: only a new one helps, and
    /// saving it restarts the daemon.
    Refused,
    /// Sync must stop until a human looks.
    Stop(StopReason),
}

/// One sync. `hosted`: the storage is Omacloud's, whose keys only its site gives.
fn run_sync(
    engine: &mut Engine,
    waiting: &mut bool,
    alerts: Option<&mut alerts::Alerts>,
    moved: &mut omacloud_core::Stats,
    hosted: bool,
) -> Synced {
    match engine.sync() {
        Ok(st) => {
            *waiting = false;
            *moved = st;
            if let Some(a) = alerts {
                a.synced();
            }
            if st != omacloud_core::Stats::default() {
                info!("synced: {st:?}");
            }
            return Synced::Ok;
        }
        Err(e) if let Some(inc) = e.downcast_ref::<omacloud_core::SyncIncomplete>().copied() => {
            *waiting = false;
            *moved = inc.stats;
            warn!(
                "sync hit round limit with local changes still pending, will retry: {:?}",
                inc.stats
            );
            return Synced::Incomplete;
        }
        Err(e) if e.downcast_ref::<Membership>() == Some(&Membership::NotApproved) => {
            if !*waiting {
                info!(
                    "waiting for approval: run `omacloud devices approve {}` on another device",
                    fingerprint(&engine.device_key())
                );
                *waiting = true;
            }
        }
        // a key change this computer missed: it may yet come back, but only
        // a person can give it the new key
        // this computer's clock is off (just after waking, before it's set
        // again): try again, and say so if it goes on
        Err(e) if clock_wrong(&e) => {
            warn!("the storage turns down requests signed at this computer's time, which is off: {e:#}");
            if let Some(a) = alerts {
                a.clock_wrong();
            }
        }
        Err(e) if key_refused(&e) => {
            warn!("the storage refused this computer's key, will retry: {e:#}");
            if let Some(a) = alerts {
                let kind = if hosted {
                    "omacloud"
                } else {
                    engine.repository().map_or("bucket", |(spec, ..)| storage_kind(&spec))
                };
                a.key_refused(kind);
            }
            return Synced::Refused;
        }
        // a rotation in progress, or a grant not written yet: wait
        Err(e) if fail::is_waiting(&e) => {
            info!("waiting: {e}");
        }
        // removed from the account, or a coordinator we can't verify: stop
        // until a human looks
        Err(e) if e.downcast_ref::<Membership>().is_some() || fail::is_unverified(&e) => {
            log::error!("refusing to sync: {e}");
            let reason = if e.downcast_ref::<Membership>() == Some(&Membership::Revoked) {
                if let Some(a) = alerts {
                    a.removed();
                }
                StopReason::Revoked
            } else {
                if let Some(a) = alerts {
                    a.unverified();
                }
                StopReason::Unverified
            };
            return Synced::Stop(reason);
        }
        Err(e) => warn!("sync failed, will retry: {e:#}"),
    }
    Synced::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_that_keeps_changing_is_pushed_in_batches() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        // five pushes go at once
        for _ in 0..5 {
            assert_eq!(pace.wait(start), None);
            pace.spend(start);
        }
        // the sixth waits its three minutes, and no longer
        assert_eq!(pace.wait(start), Some(Duration::from_secs(180)));
        assert_eq!(
            pace.wait(start + Duration::from_secs(60)),
            Some(Duration::from_secs(120))
        );
        assert_eq!(pace.wait(start + Duration::from_secs(180)), None);
        pace.spend(start + Duration::from_secs(180));
        assert!(pace.wait(start + Duration::from_secs(181)).is_some());
        // a quiet hour earns the five back, and no more
        let later = start + Duration::from_secs(3600);
        for _ in 0..5 {
            assert_eq!(pace.wait(later), None);
            pace.spend(later);
        }
        assert!(pace.wait(later).is_some());
    }

    #[test]
    fn an_account_that_made_hundreds_of_versions_today_is_pushed_more_slowly() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        let at = |minutes: u64| start + Duration::from_secs(60 * minutes);
        let mut moved = false;
        let mut saw = |pace: &mut Pace, minutes: u64, seq: u64| {
            pace.saw(at(minutes), 1_800_000_000 + 60 * minutes, seq, &mut moved)
        };
        assert_eq!(saw(&mut pace, 0, 1000), None);
        // 199 versions in the day, whoever made them: as before
        assert_eq!(saw(&mut pace, 60, 1199), None);
        // the 200th slows it to a push every fifteen minutes, with one turn in hand
        assert_eq!(saw(&mut pace, 61, 1200), Some(Duration::from_secs(900)));
        assert_eq!(pace.wait(at(61)), None);
        pace.spend(at(61));
        assert_eq!(pace.wait(at(61)), Some(Duration::from_secs(900)));
        assert_eq!(pace.wait(at(76)), None);
        // the 400th to one an hour
        assert_eq!(saw(&mut pace, 120, 1400), Some(Duration::from_secs(3600)));
        // a day on, those versions are yesterday's
        assert_eq!(saw(&mut pace, 120 + 24 * 60, 1400), Some(Duration::from_secs(180)));
        assert_eq!(saw(&mut pace, 121 + 24 * 60, 1401), None);

        // the count kept on disk carries over a restart: a busy day stays busy
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("pace.json");
        let mut busy = Pace::new(start);
        let mut moved = false;
        assert_eq!(busy.saw(start, 1_800_000_000, 5000, &mut moved), None);
        assert!(moved);
        busy.save(&file);
        let mut restarted = Pace::new(start);
        restarted.load(&file);
        assert_eq!(
            restarted.saw(start, 1_800_000_600, 5250, &mut moved),
            Some(Duration::from_secs(900))
        );
        // a lower version number is another count: it begins again
        assert_eq!(
            restarted.saw(start, 1_800_000_700, 10, &mut moved),
            Some(Duration::from_secs(180))
        );
    }

    #[test]
    fn an_upgrade_is_noticed() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("omacloud");
        fs::write(&path, "old")?;
        let m = fs::metadata(&path)?;
        let exe = Exe {
            path: path.clone(),
            id: (m.dev(), m.ino()),
        };
        assert!(!exe.replaced());
        // as pacman installs: the new file renamed over the old
        let new = tmp.path().join("omacloud.new");
        fs::write(&new, "new")?;
        let old = fs::File::open(&path)?; // keep the old inode alive
        fs::rename(&new, &path)?;
        assert!(exe.replaced());
        drop(old);
        fs::remove_file(&path)?;
        assert!(!exe.replaced());
        Ok(())
    }

    #[test]
    fn a_folder_made_again_is_watched_again() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("Documents");
        let (tx, rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(e) = res {
                _ = tx.send(e.paths);
            }
        })?;
        let mut watches = Watches::new(watcher);
        let wanted = [(dir.clone(), RecursiveMode::Recursive)];
        assert!(!watches.follow(&wanted)); // not there yet
        fs::create_dir(&dir)?;
        assert!(watches.follow(&wanted));
        assert!(!watches.follow(&wanted));
        fs::remove_dir(&dir)?;
        fs::create_dir(&dir)?;
        assert!(watches.follow(&wanted));
        while rx.try_recv().is_ok() {}
        fs::write(dir.join("new.txt"), "hi")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = false;
        while !seen && Instant::now() < deadline {
            if let Ok(paths) = rx.recv_timeout(Duration::from_millis(100)) {
                seen = paths.contains(&dir.join("new.txt"));
            }
        }
        assert!(seen, "no event from the folder made again");
        Ok(())
    }

    #[test]
    fn removed_folders_are_unwatched_and_cleared_from_failing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let keep = tmp.path().join("Documents");
        let drop_dir = tmp.path().join("Pictures");
        fs::create_dir(&keep)?;
        fs::create_dir(&drop_dir)?;
        let (tx, rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(e) = res {
                _ = tx.send(e.paths);
            }
        })?;
        let mut watches = Watches::new(watcher);
        assert!(watches.follow(&[
            (keep.clone(), RecursiveMode::Recursive),
            (drop_dir.clone(), RecursiveMode::Recursive),
        ]));
        assert!(watches.dirs.contains_key(&keep));
        assert!(watches.dirs.contains_key(&drop_dir));
        let stale_fail = tmp.path().join("NoLongerWanted");
        _ = watches.failing.insert(stale_fail.clone());

        // Removing drop_dir from wanted unwatches it and drops stale failing entries.
        assert!(!watches.follow(&[(keep.clone(), RecursiveMode::Recursive)]));
        assert!(watches.dirs.contains_key(&keep));
        assert!(!watches.dirs.contains_key(&drop_dir));
        assert!(!watches.failing.contains(&stale_fail));

        while rx.try_recv().is_ok() {}
        fs::write(drop_dir.join("ignored.txt"), "quiet")?;
        fs::write(keep.join("active.txt"), "hi")?;

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_keep = false;
        let mut saw_dropped = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(paths) => {
                    if paths.contains(&drop_dir.join("ignored.txt")) {
                        saw_dropped = true;
                    }
                    if paths.contains(&keep.join("active.txt")) {
                        saw_keep = true;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) if saw_keep => break,
                Err(_) => {}
            }
        }
        assert!(saw_keep, "still-watched folder must deliver events");
        assert!(!saw_dropped, "unwatched folder must not emit events");
        Ok(())
    }

    #[test]
    fn paused_and_non_hosted_loops_do_not_run_or_advance_packages_or_quota() {
        let mut quota_at = None;
        let mut adding = true;
        let hour = Duration::from_secs(3600);

        // MED-16: non-hosted (or missing subscription key) must NOT advance quota_at or clear adding.
        assert!(!take_quota_turn(false, false, false, &mut quota_at, &mut adding, hour));
        assert!(quota_at.is_none());
        assert!(adding);
        assert!(!take_quota_turn(false, true, false, &mut quota_at, &mut adding, hour));
        assert!(quota_at.is_none());
        assert!(adding);

        // LOW-9: paused state blocks both packages/web-links and hosted quota checks without advancing timers.
        assert!(!packages_due(true, None));
        assert!(!take_quota_turn(true, true, true, &mut quota_at, &mut adding, hour));
        assert!(quota_at.is_none());
        assert!(adding);

        // Once unpaused and hosted markers exist, both run immediately on the first pass.
        assert!(packages_due(false, None));
        assert!(take_quota_turn(false, true, true, &mut quota_at, &mut adding, hour));
        assert!(quota_at.is_some());
        assert!(!adding);
        // Immediate re-check waits for the interval.
        assert!(!take_quota_turn(false, true, true, &mut quota_at, &mut adding, hour));
    }
}
