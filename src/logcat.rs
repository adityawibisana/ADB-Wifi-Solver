//! Streams `adb logcat` from the phones ticked in the Logcat tab into one
//! buffer the window reads from, and keeps a pid -> process name map per
//! phone so the window can filter by app.
//!
//! Each phone is followed by its serial number, not its adb serial, so a
//! phone that drops off Wi-Fi and comes back on another port is picked up
//! again, from the last line it sent.

use crate::adb::Adb;
use serde::Serialize;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Lines kept for the window. It keeps as many itself, so this only has to
/// cover what arrives while it isn't reading, like while a menu is open.
const MAX_LINES: usize = 20_000;
/// Lines from before the phone was ticked to start with.
const FIRST_LINES: &str = "500";
/// Most lines handed to the window per read, so a flood doesn't stall it.
const MAX_CHUNK: usize = 5_000;
const PS_EVERY: Duration = Duration::from_secs(5);
/// After a phone starts streaming or a line comes from an unknown process,
/// the process list is read again this soon, so a burst of them is one read.
const PS_SOON: Duration = Duration::from_millis(300);
const RETRY: Duration = Duration::from_secs(1);
/// A process map grown past this is replaced instead of added to.
const MAX_PROCS: usize = 5_000;
/// Prints the phone's clock and time zone; see [`parse_clock`].
const DATE: &str = "date '+%s.%N %z' 2>/dev/null";
/// First Android version (8.0) whose logcat surely knows `-v year -v zone`.
const YEAR_ZONE_SDK: u32 = 26;
/// How far (ms) a phone's clock may be behind a cutoff before it counts as set back.
const CLOCK_SLACK: i64 = 10_000;
/// How long to wait for a phone to answer a short command.
const ANSWER: Duration = Duration::from_secs(5);

/// One logcat line. Field names are one letter: there can be a lot of them.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Line {
    /// The [`Stream`] it came from.
    #[serde(rename = "d")]
    pub dev: u16,
    /// `MM-DD hh:mm:ss.mmm` as the phone printed it.
    #[serde(rename = "w")]
    pub time: String,
    /// The same in ms since 1970 UTC, if the phone printed the year and zone.
    #[serde(skip)]
    at: Option<i64>,
    #[serde(rename = "p")]
    pub pid: u32,
    #[serde(rename = "t")]
    pub tid: u32,
    /// `V`, `D`, `I`, `W`, `E` or `F`; `?` for a line that didn't parse.
    #[serde(rename = "l")]
    pub level: char,
    #[serde(rename = "g")]
    pub tag: String,
    #[serde(rename = "m")]
    pub msg: String,
}

/// What a phone's stream is doing.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", content = "text", rename_all = "camelCase")]
pub enum Status {
    Starting,
    Streaming,
    /// The phone isn't connected; it's picked up again when it is.
    Waiting,
    Stopped,
    Error(String),
}

/// Reports the adb to use and the phone's adb serial for a serial number, if it is connected.
pub type Resolve = Arc<dyn Fn(&str) -> Option<(Adb, String)> + Send + Sync>;
pub type Notify = Arc<dyn Fn() + Send + Sync>;

struct Stream {
    id: u16,
    serialno: String,
    watched: bool,
    /// Bumped on every tick and untick; a reader thread from an older one quits.
    generation: u64,
    status: Status,
    child: Option<Child>,
    procs: HashMap<u32, String>,
    /// `ps -A -o PID,NAME` listed next to nothing: an old phone, use plain `ps`.
    old_ps: bool,
    /// Time of the last line, in ms since 1970 UTC and as printed, to resume from after a reconnect.
    last: Option<(i64, String)>,
    /// Hashes of the lines with that time, so resuming doesn't repeat them.
    last_keys: HashSet<u64>,
    /// While resuming: skip lines up to this time that were seen already.
    resume_from: Option<i64>,
    /// Pids of lines that weren't in `procs`, already asked about, so a process
    /// that ended before it could be listed doesn't keep asking.
    asked: HashSet<u32>,
    /// The phone's clock when Clear was last pressed; lines up to then are
    /// dropped. All clocks here are ms since 1970 UTC, by the phone's clock.
    cutoff: Option<i64>,
    /// The phone's clock when last read, and this PC's just before that.
    /// Not an `Instant`: those can stop while the PC sleeps.
    clock: Option<(i64, SystemTime)>,
    /// The phone's time zone, in ms ahead of UTC.
    zone: i64,
    /// Its logcat can print the year and zone.
    year_zone: bool,
    /// Clear was pressed then, and `cutoff` is an estimate until the clock is read again.
    cleared_at: Option<SystemTime>,
    /// Bumped by every Clear.
    clears: u64,
    /// Lines that arrived after Clear, held until `cutoff` is sure.
    held: Option<Vec<Line>>,
}

impl Stream {
    fn new(id: u16, serialno: &str, cutoff: Option<i64>) -> Stream {
        Stream {
            id,
            serialno: serialno.to_string(),
            watched: false,
            generation: 0,
            status: Status::Stopped,
            child: None,
            procs: HashMap::new(),
            old_ps: false,
            last: None,
            last_keys: HashSet::new(),
            resume_from: None,
            asked: HashSet::new(),
            cutoff,
            clock: None,
            zone: 0,
            year_zone: false,
            cleared_at: None,
            clears: 0,
            held: None,
        }
    }

    /// What the phone's clock says at `at`, going by when it was last read.
    fn now(&self, at: SystemTime) -> Option<i64> {
        self.clock.map(|(ms, read)| ms + ms_between(read, at))
    }

    /// Drops everything the phone logged up to `at`.
    fn clear(&mut self, at: SystemTime) {
        let now = self.now(at);
        // A last line from well after now is from before the phone's clock was set back.
        let last = self.last.as_ref().map(|l| l.0).filter(|l| now.is_none_or(|n| *l <= n + CLOCK_SLACK));
        self.cutoff = now.max(last).or(self.cutoff);
        self.cleared_at = Some(at);
        self.clears += 1;
        // Not connected: the clock is read before its next line anyway.
        self.held = (self.watched && self.status == Status::Streaming).then(Vec::new);
    }

    /// Notes the phone's clock and zone, read just after `at`.
    fn set_clock(&mut self, (ms, zone): (i64, i64), at: SystemTime) {
        if self.clock.is_some_and(|(_, read)| read > at) {
            return; // a slower answer to an earlier question
        }
        self.clock = Some((ms, at));
        self.zone = zone;
        if let Some(cleared) = self.cleared_at.filter(|c| *c <= at) {
            // The clock may have been changed since the reading `clear` went by.
            self.cutoff = Some(ms - ms_between(cleared, at));
            self.cleared_at = None;
        }
        // Set back past the cutoff, which would now hide new lines.
        self.cutoff = self.cutoff.filter(|c| *c <= ms + CLOCK_SLACK);
    }

    /// When the phone logged a line, in ms since 1970 UTC.
    fn time_of(&self, line: &Line) -> Option<i64> {
        line.at.or_else(|| {
            let at = SystemTime::now();
            let near = self.now(at).unwrap_or_else(|| ms_between(UNIX_EPOCH, at));
            Some(line_ms(&line.time, near + self.zone)? - self.zone)
        })
    }

    fn is_cleared(&self, at: Option<i64>) -> bool {
        self.cutoff.zip(at).is_some_and(|(c, t)| t <= c)
    }
}

#[derive(Default)]
struct Buffer {
    lines: VecDeque<Line>,
    /// Number of lines ever added, so the window can fetch only new ones.
    total: u64,
}

impl Buffer {
    fn push(&mut self, line: Line) {
        if self.lines.len() >= MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
        self.total += 1;
    }
}

/// Each phone's [`Stream::cutoff`] by serial number, kept in a file so
/// cleared lines don't come back after a restart either.
#[derive(Default)]
struct Cutoffs {
    path: Option<PathBuf>,
    /// What this copy of the app last read from or wrote to the file.
    known: HashMap<String, i64>,
}

impl Cutoffs {
    fn read(&self) -> HashMap<String, i64> {
        let text = self.path.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
        text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    /// Writes the cutoffs that changed. Others in the file are left alone:
    /// another copy of the app may have written them.
    fn save(&mut self, streams: &[Stream]) -> Result<(), String> {
        let changed: Vec<&Stream> = streams.iter().filter(|s| self.known.get(&s.serialno) != s.cutoff.as_ref()).collect();
        if changed.is_empty() {
            return Ok(());
        }
        if let Some(path) = &self.path {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            // Unlocked when dropped. Some network drives can't lock: go on without.
            let lock = std::fs::File::create(path.with_extension("lock")).map_err(|e| e.to_string())?;
            let _ = lock.lock();
            let mut all = self.read();
            set_cutoffs(&mut all, &changed);
            // To a temporary file first, so a crash can't leave half a file.
            let tmp = path.with_extension("json.tmp");
            let text = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
            std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        }
        set_cutoffs(&mut self.known, &changed);
        Ok(())
    }
}

fn set_cutoffs(map: &mut HashMap<String, i64>, streams: &[&Stream]) {
    for s in streams {
        match s.cutoff {
            Some(c) => map.insert(s.serialno.clone(), c),
            None => map.remove(&s.serialno),
        };
    }
}

pub struct Logcat {
    buf: Mutex<Buffer>,
    /// Signalled when there's something new to [`read`](Self::read).
    news: Condvar,
    streams: Mutex<Vec<Stream>>,
    procs_version: AtomicU64,
    /// Set to read the process lists now instead of at the next [`PS_EVERY`].
    ps_now: (Mutex<bool>, Condvar),
    resolve: OnceLock<Resolve>,
    notify: OnceLock<Notify>,
    /// Locked after `streams`.
    cutoffs: Mutex<Cutoffs>,
}

/// A phone's stream as the window sees it.
#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub id: u16,
    pub serialno: String,
    pub watched: bool,
    pub status: Status,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Chunk {
    /// Number of lines ever added before the first line in `lines`.
    first: u64,
    total: u64,
    lines: Vec<Line>,
    procs_version: u64,
    /// Every phone's processes, when they changed since the version asked about.
    procs: Option<Vec<Procs>>,
}

#[derive(Serialize)]
pub struct Procs {
    id: u16,
    /// `[pid, name]` pairs.
    list: Vec<(u32, String)>,
}

impl Logcat {
    pub fn new() -> Arc<Logcat> {
        Arc::new(Logcat {
            buf: Mutex::default(),
            news: Condvar::new(),
            streams: Mutex::default(),
            procs_version: AtomicU64::new(1),
            ps_now: (Mutex::new(false), Condvar::new()),
            resolve: OnceLock::new(),
            notify: OnceLock::new(),
            cutoffs: Mutex::default(),
        })
    }

    /// Sets the file that remembers what Clear removed. Call before [`watch`](Self::watch).
    pub fn load(&self, path: &Path) {
        self.cutoffs.lock().unwrap().path = Some(path.to_path_buf());
    }

    /// Forgets every line so far, and drops any the phones logged before now
    /// that arrive later. Returns the number of lines ever added, to
    /// [`read`](Self::read) on from, and whether the cutoffs could be saved.
    pub fn clear(self: &Arc<Self>) -> (u64, Result<(), String>) {
        let now = SystemTime::now();
        // Held throughout, so `ingest` can't add a line it checked before this.
        let mut streams = self.streams.lock().unwrap();
        for s in streams.iter_mut() {
            s.clear(now);
            if s.held.is_some() {
                let (me, id, serialno, clears) = (self.clone(), s.id, s.serialno.clone(), s.clears);
                thread::spawn(move || me.confirm_clear(id, &serialno, clears));
            }
        }
        let saved = self.cutoffs.lock().unwrap().save(&streams);
        let mut buf = self.buf.lock().unwrap();
        buf.lines.clear();
        (buf.total, saved)
    }

    /// Reads the phone's clock again to make its cutoff exact, then lets
    /// through the new lines held meanwhile.
    fn confirm_clear(&self, id: u16, serialno: &str, clears: u64) {
        if let Some((adb, serial)) = self.resolve(serialno) {
            self.read_clock(id, &adb, &serial);
        }
        let mut streams = self.streams.lock().unwrap();
        let s = &mut streams[id as usize];
        if s.clears != clears {
            return; // cleared again: that one's thread does it
        }
        let held = s.held.take().unwrap_or_default();
        let mut buf = self.buf.lock().unwrap();
        for line in held {
            if !s.is_cleared(line.at) {
                buf.push(line);
            }
        }
        drop(buf);
        self.news.notify_all();
    }

    /// Erases the logs kept on the phones being streamed, for every tool that
    /// reads them. Returns the serial numbers of those that failed, and why.
    pub fn erase(&self) -> Vec<(String, String)> {
        let phones: Vec<String> = self.streams.lock().unwrap().iter().filter(|s| s.watched).map(|s| s.serialno.clone()).collect();
        let erase = |serialno: &str| {
            let (adb, serial) = self.resolve(serialno).ok_or("not connected")?;
            let out = adb.run(&["-s", &serial, "logcat", "-c"], ANSWER * 2)?;
            let text = out.text.trim();
            // Some phones report a buffer they couldn't clear and still succeed.
            if out.success && !text.contains("failed to clear") {
                return Ok(());
            }
            Err(if text.is_empty() { "adb logcat -c failed".to_string() } else { text.to_string() })
        };
        thread::scope(|scope| {
            let running: Vec<_> = phones.iter().map(|p| (p, scope.spawn(|| erase(p)))).collect();
            running
                .into_iter()
                .filter_map(|(p, t)| t.join().unwrap_or_else(|_| Err("adb logcat -c failed".into())).err().map(|e| (p.clone(), e)))
                .collect()
        })
    }

    /// Reads the phone's clock, zone and Android version.
    fn read_clock(&self, id: u16, adb: &Adb, serial: &str) {
        let at = SystemTime::now();
        let cmd = format!("{DATE}; getprop ro.build.version.sdk");
        let Ok(out) = adb.quiet().run(&["-s", serial, "shell", &cmd], ANSWER) else { return };
        if let Some(sdk) = out.text.lines().find_map(|l| l.trim().parse::<u32>().ok()) {
            self.streams.lock().unwrap()[id as usize].year_zone = sdk >= YEAR_ZONE_SDK;
        }
        if let Some(clock) = out.text.lines().find_map(parse_clock) {
            self.set_clock(id, clock, at);
        }
    }

    fn set_clock(&self, id: u16, clock: (i64, i64), at: SystemTime) {
        let mut streams = self.streams.lock().unwrap();
        streams[id as usize].set_clock(clock, at);
        // If it fails, the next reading tries again.
        let _ = self.cutoffs.lock().unwrap().save(&streams);
    }

    /// Hooks it up to the device list and starts reading process lists.
    pub fn start(self: &Arc<Self>, resolve: Resolve, notify: Notify) {
        let _ = self.resolve.set(resolve);
        let _ = self.notify.set(notify);
        let me = self.clone();
        thread::spawn(move || loop {
            me.wait_for_ps();
            me.read_procs();
        });
    }

    /// Asks for the process lists to be read now: an app filter shows nothing
    /// for a process until its name is known.
    fn want_procs(&self) {
        let (now, cv) = &self.ps_now;
        *now.lock().unwrap() = true;
        cv.notify_one();
    }

    fn wait_for_ps(&self) {
        let (now, cv) = &self.ps_now;
        let mut flag = now.lock().unwrap();
        if !*flag {
            flag = cv.wait_timeout(flag, PS_EVERY).unwrap().0;
        }
        let soon = std::mem::take(&mut *flag);
        drop(flag);
        if soon {
            thread::sleep(PS_SOON);
            *now.lock().unwrap() = false; // asked again while waiting: this read covers it
        }
    }

    fn changed(&self) {
        if let Some(n) = self.notify.get() {
            n();
        }
    }

    fn resolve(&self, serialno: &str) -> Option<(Adb, String)> {
        self.resolve.get().and_then(|r| r(serialno))
    }

    /// Starts streaming the phone with this serial number.
    pub fn watch(self: &Arc<Self>, serialno: &str) {
        let (id, generation) = {
            let mut streams = self.streams.lock().unwrap();
            let s = match streams.iter().position(|s| s.serialno == serialno) {
                Some(i) => &mut streams[i],
                None => {
                    let id = streams.len() as u16;
                    let mut cutoffs = self.cutoffs.lock().unwrap();
                    let cutoff = cutoffs.read().get(serialno).copied();
                    cutoffs.known.extend(cutoff.map(|c| (serialno.to_string(), c)));
                    streams.push(Stream::new(id, serialno, cutoff));
                    streams.last_mut().unwrap()
                }
            };
            if s.watched {
                return;
            }
            s.watched = true;
            s.generation += 1;
            s.status = Status::Starting;
            (s.id, s.generation)
        };
        self.changed();
        let me = self.clone();
        thread::spawn(move || me.run(id, generation));
    }

    /// Stops streaming a phone. Its lines are kept.
    pub fn unwatch(&self, serialno: &str) {
        let child = {
            let mut streams = self.streams.lock().unwrap();
            let Some(s) = streams.iter_mut().find(|s| s.serialno == serialno) else { return };
            s.watched = false;
            s.generation += 1;
            s.status = Status::Stopped;
            s.child.take()
        };
        if let Some(mut c) = child {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.changed();
    }

    pub fn streams(&self) -> Vec<StreamInfo> {
        self.streams
            .lock()
            .unwrap()
            .iter()
            .map(|s| StreamInfo { id: s.id, serialno: s.serialno.clone(), watched: s.watched, status: s.status.clone() })
            .collect()
    }

    /// Like [`read`](Self::read), but if there's nothing new yet, waits up to
    /// `wait` for it, so the window gets a line as soon as it arrives.
    pub fn read_wait(&self, from: u64, procs_version: u64, wait: Duration) -> Chunk {
        let until = Instant::now() + wait;
        let mut buf = self.buf.lock().unwrap();
        while buf.total <= from && self.procs_version.load(Ordering::Relaxed) == procs_version {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            buf = self.news.wait_timeout(buf, left).unwrap().0;
        }
        drop(buf);
        self.read(from, procs_version)
    }

    /// Notes that a process list changed. Call without holding `buf`.
    fn procs_changed(&self) {
        // Under the lock, so a reader about to wait can't miss it.
        let _buf = self.buf.lock().unwrap();
        self.procs_version.fetch_add(1, Ordering::Relaxed);
        self.news.notify_all();
    }

    /// Lines after the first `from` ever added (as many as are still kept, up
    /// to [`MAX_CHUNK`]), and the process lists if newer than `procs_version`.
    pub fn read(&self, from: u64, procs_version: u64) -> Chunk {
        let buf = self.buf.lock().unwrap();
        let first_kept = buf.total - buf.lines.len() as u64;
        let first = from.clamp(first_kept, buf.total);
        let lines = buf.lines.range((first - first_kept) as usize..).take(MAX_CHUNK).cloned().collect();
        let total = buf.total;
        drop(buf);
        let version = self.procs_version.load(Ordering::Relaxed);
        let procs = (version != procs_version).then(|| {
            self.streams
                .lock()
                .unwrap()
                .iter()
                .map(|s| Procs { id: s.id, list: s.procs.iter().map(|(p, n)| (*p, n.clone())).collect() })
                .collect()
        });
        Chunk { first, total, lines, procs_version: version, procs }
    }

    /// Runs `adb logcat` for a stream until it's unticked, starting it again
    /// whenever it ends, as long as the phone is connected.
    fn run(self: Arc<Self>, id: u16, generation: u64) {
        loop {
            let serialno = {
                let mut streams = self.streams.lock().unwrap();
                let s = &mut streams[id as usize];
                if s.generation != generation {
                    return;
                }
                s.resume_from = s.last.as_ref().map(|l| l.0);
                s.serialno.clone()
            };
            let Some((adb, serial)) = self.resolve(&serialno) else {
                self.set_status(id, generation, Status::Waiting);
                thread::sleep(RETRY);
                continue;
            };
            // Before any line: a cutoff may no longer fit the phone's clock.
            self.read_clock(id, &adb, &serial);
            let (since, year_zone) = {
                let streams = self.streams.lock().unwrap();
                let s = &streams[id as usize];
                let since = match &s.last {
                    Some((ms, _)) if s.year_zone => format!("{}.{:03}", ms.div_euclid(1000), ms.rem_euclid(1000)),
                    Some((_, printed)) => printed.clone(),
                    None => FIRST_LINES.to_string(),
                };
                (since, s.year_zone)
            };
            let mut args = vec!["-s", &serial, "logcat", "-v", "threadtime"];
            if year_zone {
                args.extend(["-v", "year", "-v", "zone"]);
            }
            args.extend(["-T", &since]);
            let mut child = match adb.spawn(&args) {
                Ok(c) => c,
                Err(e) => {
                    self.set_status(id, generation, Status::Error(e));
                    thread::sleep(RETRY * 3);
                    continue;
                }
            };
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            {
                let mut streams = self.streams.lock().unwrap();
                let s = &mut streams[id as usize];
                if s.generation != generation {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                s.child = Some(child);
                s.status = Status::Streaming;
            }
            self.changed();
            self.want_procs();

            let errors = Arc::new(Mutex::new(String::new()));
            if let Some(mut pipe) = stderr {
                let errors = errors.clone();
                thread::spawn(move || {
                    let mut text = String::new();
                    let _ = pipe.read_to_string(&mut text);
                    *errors.lock().unwrap() = text;
                });
            }
            if let Some(out) = stdout {
                let mut reader = BufReader::new(out);
                let mut raw = Vec::new();
                loop {
                    raw.clear();
                    match reader.read_until(b'\n', &mut raw) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => self.ingest(id, generation, &String::from_utf8_lossy(&raw)),
                    }
                }
            }

            let child = {
                let mut streams = self.streams.lock().unwrap();
                let s = &mut streams[id as usize];
                if s.generation != generation {
                    return; // unticked; unwatch killed it
                }
                s.child.take()
            };
            if let Some(mut c) = child {
                let _ = c.wait();
            }
            thread::sleep(Duration::from_millis(200)); // let stderr arrive
            let err = errors.lock().unwrap().trim().to_string();
            // Gone from adb's list: wait for it. Still there: logcat failed or
            // was killed, so start it again.
            let status = match self.resolve(&serialno) {
                Some(_) if !err.is_empty() => Status::Error(err),
                Some(_) => Status::Starting,
                None => Status::Waiting,
            };
            self.set_status(id, generation, status);
            thread::sleep(RETRY);
        }
    }

    fn set_status(&self, id: u16, generation: u64, status: Status) {
        let mut streams = self.streams.lock().unwrap();
        let s = &mut streams[id as usize];
        if s.generation == generation && s.status != status {
            s.status = status;
            drop(streams);
            self.changed();
        }
    }

    fn ingest(&self, id: u16, generation: u64, raw: &str) {
        let raw = raw.trim_end_matches(['\r', '\n']);
        if raw.is_empty() || raw.starts_with("--------- ") {
            return; // "beginning of main" and other buffer markers
        }
        let mut streams = self.streams.lock().unwrap();
        let s = &mut streams[id as usize];
        if s.generation != generation {
            return;
        }
        let mut line = match parse_line(raw) {
            Some(mut l) => {
                l.dev = id;
                l
            }
            None => Line {
                dev: id,
                time: s.last.as_ref().map(|l| l.1.clone()).unwrap_or_default(),
                at: s.last.as_ref().map(|l| l.0),
                pid: 0,
                tid: 0,
                level: '?',
                tag: String::new(),
                msg: raw.to_string(),
            },
        };
        let key = {
            // Without the time as printed, which changes with the phone's zone.
            let mut h = DefaultHasher::new();
            (line.pid, line.tid, line.level, &line.tag, &line.msg).hash(&mut h);
            h.finish()
        };
        line.at = s.time_of(&line);
        if let (Some(from), Some(at)) = (s.resume_from, line.at) {
            if at < from || (at == from && s.last_keys.contains(&key)) {
                return; // sent before the reconnect
            }
            if at > from {
                s.resume_from = None;
            }
        }
        if let Some(at) = line.at {
            if s.last.as_ref().map(|l| l.0) != Some(at) {
                s.last = Some((at, line.time.clone()));
                s.last_keys.clear();
            }
        }
        s.last_keys.insert(key);
        let mut started = false;
        if line.tag == "ActivityManager" {
            if let Some((pid, name)) = parse_start_proc(&line.msg) {
                s.procs.insert(pid, name);
                started = true;
            }
        }
        // Checked after the above: a dropped line still tells where to resume and which app a PID is.
        if s.is_cleared(line.at) {
            if started {
                self.procs_changed();
            }
            return;
        }
        let unknown = line.pid != 0 && !s.procs.contains_key(&line.pid) && s.asked.insert(line.pid);
        if s.asked.len() > MAX_PROCS {
            s.asked.clear();
        }
        if started {
            self.procs_changed();
        }
        if unknown {
            self.want_procs();
        }

        if let Some(held) = &mut s.held {
            held.push(line);
            return;
        }
        // `streams` is still locked, so `clear` can't come between the check above and this.
        self.buf.lock().unwrap().push(line);
        self.news.notify_all();
    }

    /// Reads the process list of every phone being streamed.
    fn read_procs(&self) {
        let targets: Vec<(u16, String, bool)> = self
            .streams
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.watched && s.status == Status::Streaming)
            .map(|s| (s.id, s.serialno.clone(), s.old_ps))
            .collect();
        for (id, serialno, old_ps) in targets {
            let Some((adb, serial)) = self.resolve(&serialno) else { continue };
            let adb = adb.quiet();
            let ps = |old: bool| {
                let cmd = if old { "ps" } else { "ps -A -o PID,NAME" };
                let at = SystemTime::now();
                let out = adb.run(&["-s", &serial, "shell", &format!("{DATE}; {cmd}")], Duration::from_secs(5))?;
                // The clock is on the first line, if the phone could print it.
                let (first, rest) = out.text.split_once('\n').unwrap_or((&out.text, ""));
                Ok::<_, String>(match parse_clock(first) {
                    Some(clock) => {
                        self.set_clock(id, clock, at);
                        parse_ps(rest)
                    }
                    None => parse_ps(&out.text),
                })
            };
            let Ok(mut list) = ps(old_ps) else { continue };
            let mut old_ps = old_ps;
            if list.len() < 5 {
                // Listed next to nothing: try the other form right away.
                old_ps = !old_ps;
                let Ok(other) = ps(old_ps) else { continue };
                list = other;
            }
            let mut streams = self.streams.lock().unwrap();
            let s = &mut streams[id as usize];
            if list.len() < 5 {
                continue;
            }
            s.old_ps = old_ps;
            if s.procs.len() + list.len() > MAX_PROCS {
                s.procs.clear();
            }
            // Added to, not replaced: lines of processes that ended still show their app.
            let mut changed = false;
            for (pid, name) in list {
                if s.procs.get(&pid) != Some(&name) {
                    s.procs.insert(pid, name);
                    changed = true;
                }
            }
            // A PID can come back as another process: ask again about any that turn up unknown after this.
            s.asked.clear();
            drop(streams);
            if changed {
                self.procs_changed();
            }
        }
    }
}

/// Ms from `a` to `b`; 0 if `b` is earlier.
fn ms_between(a: SystemTime, b: SystemTime) -> i64 {
    b.duration_since(a).map_or(0, |d| d.as_millis() as i64)
}

/// Days from 1970-01-01 to a date.
fn days(year: i64, month: i64, day: i64) -> i64 {
    // Years counted from March, so a leap day comes last.
    let y = if month <= 2 { year - 1 } else { year };
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + of_year - 719_468
}

/// Month, day and ms of the day from `MM-DD hh:mm:ss`, which may be followed
/// by `.` and a fraction. Without one it's the end of that second.
fn parse_time(s: &str) -> Option<(i64, i64, i64)> {
    let num = |from: usize| s.get(from..from + 2)?.parse::<i64>().ok();
    let ms = s.get(15..18).and_then(|f| f.parse::<i64>().ok()).unwrap_or(999);
    Some((num(0)?, num(3)?, ((num(6)? * 60 + num(9)?) * 60 + num(12)?) * 1000 + ms))
}

/// A time zone like `+0700`, in ms ahead of UTC.
fn parse_zone(s: &str) -> Option<i64> {
    let sign = match s.get(..1)? {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let num = |from: usize| s.get(from..from + 2)?.parse::<i64>().ok();
    Some(sign * (num(1)? * 60 + num(3)?) * 60_000)
}

/// What [`DATE`] printed, like `1798539710.043358937 +0700`: the phone's clock
/// in ms since 1970 UTC, and its zone in ms ahead of that. Old phones don't
/// know `%N`; then it's the end of that second.
fn parse_clock(s: &str) -> Option<(i64, i64)> {
    let (clock, zone) = s.trim().split_once(' ')?;
    let (secs, fraction) = clock.split_once('.')?;
    let ms = fraction.get(..3).and_then(|f| f.parse::<i64>().ok()).unwrap_or(999);
    Some((secs.parse::<i64>().ok()? * 1000 + ms, parse_zone(zone)?))
}

/// A logcat time without a year, in ms since 1970 local time, in the year that puts it closest to `near`.
fn line_ms(time: &str, near: i64) -> Option<i64> {
    let (month, day, ms) = parse_time(time)?;
    let year = 1970 + near.div_euclid(31_556_952_000);
    (year - 1..=year + 1).map(|y| days(y, month, day) * 86_400_000 + ms).min_by_key(|t| (t - near).abs())
}

/// Splits off the first whitespace-separated word.
fn word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let end = s.find(char::is_whitespace)?;
    Some((&s[..end], &s[end..]))
}

/// Parses a `logcat -v threadtime` line:
/// `11-29 14:24:01.123  1234  1250 I ActivityManager: Start proc ...`,
/// or one with `-v year -v zone`: `2026-11-29 14:24:01.123 +0700  1234 ...`.
pub fn parse_line(raw: &str) -> Option<Line> {
    if raw.as_bytes().get(4) == Some(&b'-') {
        let year = raw.get(..4)?.parse().ok()?;
        let time = raw.get(5..23)?;
        let (zone, rest) = word(raw.get(23..)?)?;
        let (month, day, ms) = parse_time(time)?;
        let at = days(year, month, day) * 86_400_000 + ms - parse_zone(zone)?;
        return Some(Line { at: Some(at), ..parse_line(&format!("{time}{rest}"))? });
    }
    let time = raw.get(..18)?;
    let b = time.as_bytes();
    if b[2] != b'-' || b[5] != b' ' || b[8] != b':' || b[11] != b':' || b[14] != b'.' {
        return None;
    }
    let (pid, rest) = word(&raw[18..])?;
    let (tid, rest) = word(rest)?;
    let rest = rest.trim_start();
    let mut chars = rest.chars();
    let level = chars.next().filter(|c| "VDIWEFAS".contains(*c))?;
    let rest = chars.as_str();
    if !rest.starts_with(' ') {
        return None;
    }
    let rest = rest.trim_start();
    let (tag, msg) = match rest.find(": ") {
        Some(i) => (rest[..i].trim_end(), &rest[i + 2..]),
        None => (rest.strip_suffix(':').unwrap_or(rest).trim_end(), ""),
    };
    Some(Line {
        dev: 0,
        time: time.to_string(),
        at: None,
        pid: pid.parse().ok()?,
        tid: tid.parse().ok()?,
        level: if level == 'A' { 'F' } else { level },
        tag: tag.to_string(),
        msg: msg.to_string(),
    })
}

/// Pid and name pairs from `ps -A -o PID,NAME`, or from plain `ps` on old
/// phones (`USER PID PPID VSIZE RSS WCHAN PC NAME`, with an unlabelled
/// state column, so the name is taken as the last word).
pub fn parse_ps(text: &str) -> Vec<(u32, String)> {
    let mut lines = text.lines();
    let Some(header) = lines.next() else { return Vec::new() };
    let Some(pid_col) = header.split_whitespace().position(|h| h == "PID") else { return Vec::new() };
    lines
        .filter_map(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            let pid = parts.get(pid_col)?.parse().ok()?;
            let name = parts.last().filter(|_| parts.len() > pid_col + 1)?;
            Some((pid, name.to_string()))
        })
        .collect()
}

/// The process ActivityManager started: `Start proc 12345:com.example.app/u0a123 for activity ...`.
pub fn parse_start_proc(msg: &str) -> Option<(u32, String)> {
    let rest = msg.strip_prefix("Start proc ")?;
    let (pid, rest) = rest.split_once(':')?;
    let name = rest.split(['/', ' ']).next()?;
    Some((pid.parse().ok()?, name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phone being streamed, without adb.
    fn streaming() -> Arc<Logcat> {
        let l = Logcat::new();
        l.streams.lock().unwrap().push(Stream {
            watched: true,
            generation: 1,
            status: Status::Streaming,
            ..Stream::new(0, "test", None)
        });
        l
    }

    /// The lines there are, once those held after a Clear are through.
    fn messages(l: &Logcat) -> Vec<String> {
        while l.streams.lock().unwrap()[0].held.is_some() {
            thread::sleep(Duration::from_millis(1));
        }
        l.read(0, 1).lines.into_iter().map(|l| l.msg).collect()
    }

    /// A time like `2026-01-02 03:04:05.006 +0700`, as [`parse_clock`] returns it.
    fn clock(s: &str) -> (i64, i64) {
        let at = parse_line(&format!("{s} 1 1 I T: m")).unwrap().at.unwrap();
        (at, parse_zone(&s[24..]).unwrap())
    }

    #[test]
    fn clear_drops_buffered_and_late_lines() {
        let l = streaming();
        l.set_clock(0, clock("2026-01-02 03:04:10.000 +0700"), SystemTime::now());
        l.ingest(0, 1, "2026-01-02 03:04:05.006 +0700 10 11 E Tag: shown");
        let (total, saved) = l.clear();
        saved.unwrap();
        assert_eq!(total, 1);
        assert!(messages(&l).is_empty(), "gone even when read from the start");
        l.ingest(0, 1, "2026-01-02 03:04:09.000 +0700 10 11 E Tag: logged before, arrived after");
        l.ingest(0, 1, "a line without a time, after a dropped one");
        l.ingest(0, 1, "2026-01-02 05:04:09.000 +0900 10 11 E Tag: the same, after the zone changed");
        l.ingest(0, 1, "2026-01-02 03:05:00.000 +0700 10 11 E Tag: new");
        l.ingest(0, 1, "2026-01-02 02:06:00.000 +0600 10 11 E Tag: new, further west");
        assert_eq!(messages(&l), ["new", "new, further west"]);
        assert_eq!(l.read(total, 1).first, total);
    }

    #[test]
    fn clear_drops_late_lines_of_old_phones() {
        let l = streaming();
        let t = "01-02 03:04:10.000";
        // Around the real time, which gives lines without a year theirs.
        let year = 1970 + ms_between(UNIX_EPOCH, SystemTime::now()) / 31_556_952_000;
        l.set_clock(0, clock(&format!("{year}-{t} +0700")), SystemTime::now());
        l.clear().1.unwrap();
        l.ingest(0, 1, "01-02 03:04:09.000 10 11 E Tag: old");
        l.ingest(0, 1, "12-31 23:59:59.000 10 11 E Tag: last year");
        l.ingest(0, 1, "01-02 03:05:00.000 10 11 E Tag: new");
        assert_eq!(messages(&l), ["new"]);
    }

    #[test]
    fn clear_holds_lines_until_the_clock_is_read_again() {
        let l = streaming();
        l.set_clock(0, clock("2026-06-02 03:00:00.000 +0000"), SystemTime::now());
        // The phone's clock went an hour ahead since. Set up as `clear` does, without its thread.
        l.streams.lock().unwrap()[0].clear(SystemTime::now());
        l.ingest(0, 1, "2026-06-02 04:00:01.500 +0000 10 11 E Tag: old, on its way");
        l.ingest(0, 1, "2026-06-02 04:00:03.000 +0000 10 11 E Tag: new");
        assert!(l.read(0, 1).lines.is_empty(), "held");
        l.confirm_clear(0, "test", 0);
        assert!(l.read(0, 1).lines.is_empty(), "an earlier Clear doesn't let them through");
        l.set_clock(0, clock("2026-06-02 04:00:02.000 +0000"), SystemTime::now());
        l.confirm_clear(0, "test", 1);
        assert_eq!(messages(&l), ["new"]);
    }

    #[test]
    fn a_clock_read_before_clear_does_not_settle_it() {
        let mut s = Stream::new(0, "test", None);
        let t = SystemTime::now();
        let at = |secs| t + Duration::from_secs(secs);
        s.clear(at(10));
        s.set_clock((5_000, 0), at(5));
        assert_eq!(s.cutoff, None);
        s.set_clock((12_000, 0), at(12));
        assert_eq!(s.cutoff, Some(10_000));
        s.set_clock((90_000, 0), at(11));
        assert_eq!(s.clock, Some((12_000, at(12))), "a late answer is ignored");
    }

    #[test]
    fn clear_while_disconnected_counts_the_time_since_the_clock_was_read() {
        let mut s = Stream::new(0, "test", None);
        let read = SystemTime::now();
        s.set_clock((1_000, 0), read);
        s.clear(read + Duration::from_secs(600));
        assert_eq!(s.cutoff, Some(601_000));
        assert!(s.held.is_none());
    }

    #[test]
    fn cutoff_goes_when_the_clock_is_set_back() {
        let mut s = Stream::new(0, "test", Some(100_000));
        let now = SystemTime::now();
        s.set_clock((98_000, 0), now);
        assert_eq!(s.cutoff, Some(100_000), "a little behind is only latency");
        s.set_clock((50_000, 0), now);
        assert_eq!(s.cutoff, None);
    }

    #[test]
    fn resumes_across_new_year_and_zones() {
        let l = streaming();
        l.ingest(0, 1, "2026-12-31 23:59:59.000 +0700 10 11 E Tag: a");
        {
            let s = &mut l.streams.lock().unwrap()[0];
            s.resume_from = s.last.as_ref().map(|l| l.0);
        }
        l.ingest(0, 1, "2026-12-31 23:59:58.000 +0700 10 11 E Tag: before");
        l.ingest(0, 1, "2027-01-01 01:59:59.000 +0900 10 11 E Tag: a");
        l.ingest(0, 1, "2027-01-01 00:00:01.000 +0700 10 11 E Tag: b");
        assert_eq!(messages(&l), ["a", "b"]);
    }

    #[test]
    fn cutoffs_survive_a_restart_and_another_copy_of_the_app() {
        let dir = std::env::temp_dir().join(format!("adbqr-logcat-test-{}", std::process::id()));
        let path = dir.join("logcat.json");
        let (a, b) = (streaming(), streaming());
        b.streams.lock().unwrap()[0].serialno = "other".into();
        for l in [&a, &b] {
            l.load(&path);
            l.set_clock(0, clock("2026-01-02 03:04:10.000 +0700"), SystemTime::now());
            l.clear().1.unwrap();
            messages(l);
        }
        // Not changed since, so this doesn't write over what another copy saved.
        a.set_clock(0, clock("2026-01-02 03:05:00.000 +0700"), SystemTime::now());
        let again = Logcat::new();
        again.load(&path);
        for (i, l) in [&a, &b].into_iter().enumerate() {
            let (serialno, cutoff) = {
                let s = &l.streams.lock().unwrap()[0];
                (s.serialno.clone(), s.cutoff)
            };
            again.watch(&serialno);
            assert!(cutoff.is_some());
            assert_eq!(again.streams.lock().unwrap()[i].cutoff, cutoff);
            again.unwatch(&serialno);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn erases_ticked_phones_and_reports_failures() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("adbqr-erase-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("adb");
        let script = format!("#!/bin/sh\necho \"$@\" >> '{}/calls'\n[ \"$2\" = bad ] && echo \"failed to clear the 'main' log\"\nexit 0\n", dir.display());
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let l = Logcat::new();
        for (i, (name, watched)) in [("good", true), ("bad", true), ("gone", true), ("unticked", false)].into_iter().enumerate() {
            l.streams.lock().unwrap().push(Stream { watched, ..Stream::new(i as u16, name, None) });
        }
        let _ = l.resolve.set(Arc::new(move |s: &str| (s != "gone").then(|| (Adb::new(fake.clone(), None), s.to_string()))));
        let failed = l.erase();
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        let mut calls: Vec<&str> = calls.lines().collect();
        calls.sort();
        assert_eq!(calls, ["-s bad logcat -c", "-s good logcat -c"]);
        assert_eq!(failed, [("bad".into(), "failed to clear the 'main' log".into()), ("gone".to_string(), "not connected".to_string())]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_clocks_and_zones() {
        assert_eq!(parse_clock("1798539710.043358937 +0700\r"), Some((1_798_539_710_043, 25_200_000)));
        assert_eq!(parse_clock("1709208000.N -0330"), Some((1_709_208_000_999, -12_600_000)));
        assert_eq!(clock("2024-02-29 12:00:00.250 +0000").0, 1_709_208_000_250);
        assert_eq!(clock("2026-12-29 17:21:50.043 +0700").0, 1_798_539_710_043);
        assert_eq!(parse_clock("  PID NAME"), None);
        assert_eq!(parse_clock("sh: date: not found"), None);
        let l = parse_line("2026-12-29 17:21:48.742 +0700   733  1744 W AppOps  : a: b").unwrap();
        assert_eq!((l.time.as_str(), l.pid, l.tid, l.tag.as_str(), l.msg.as_str()), ("12-29 17:21:48.742", 733, 1744, "AppOps", "a: b"));
    }

    #[test]
    fn read_wait_returns_when_a_line_arrives() {
        let l = streaming();
        let me = l.clone();
        let reader = thread::spawn(move || {
            let c = me.read_wait(0, 1, Duration::from_secs(20));
            (c, Instant::now())
        });
        thread::sleep(Duration::from_millis(50));
        let sent = Instant::now();
        l.ingest(0, 1, "01-02 03:04:05.006 10 11 E Tag: hello");
        let (c, got) = reader.join().unwrap();
        assert_eq!((c.first, c.total, c.lines[0].msg.as_str()), (0, 1, "hello"));
        assert!(got.saturating_duration_since(sent) < Duration::from_secs(5));
    }

    #[test]
    fn read_wait_returns_when_a_process_starts() {
        let l = streaming();
        let me = l.clone();
        // Already past the line, so only the new process list can wake it.
        let reader = thread::spawn(move || me.read_wait(1, 1, Duration::from_secs(20)));
        thread::sleep(Duration::from_millis(50));
        l.ingest(0, 1, "01-02 03:04:05.006 10 11 I ActivityManager: Start proc 77:com.x/u0a1 for x");
        let c = reader.join().unwrap();
        assert_eq!(c.procs.unwrap()[0].list, vec![(77, "com.x".to_string())]);
    }

    #[test]
    fn read_wait_gives_up() {
        let c = streaming().read_wait(0, 1, Duration::from_millis(20));
        assert!(c.lines.is_empty() && c.procs.is_none());
    }

    #[test]
    fn reads_in_chunks_and_drops_the_oldest() {
        let l = streaming();
        for i in 0..MAX_LINES + 10 {
            l.ingest(0, 1, &format!("01-02 03:04:05.006 10 11 E Tag: {i}"));
        }
        let c = l.read(0, 1);
        assert_eq!((c.first, c.lines.len(), c.lines[0].msg.as_str()), (10, MAX_CHUNK, "10"));
        let c = l.read(c.total - 1, 1);
        assert_eq!((c.lines.len(), c.lines[0].msg.clone()), (1, (MAX_LINES + 9).to_string()));
        assert!(l.read(c.total + 5, 1).lines.is_empty());
    }

    #[test]
    fn parses_threadtime() {
        let l = parse_line("11-29 14:24:01.123  1234  1250 I ActivityManager: Start proc 77:com.x/u0a1 for x").unwrap();
        assert_eq!(l.time, "11-29 14:24:01.123");
        assert_eq!((l.pid, l.tid, l.level), (1234, 1250, 'I'));
        assert_eq!(l.tag, "ActivityManager");
        assert_eq!(l.msg, "Start proc 77:com.x/u0a1 for x");
    }

    #[test]
    fn parses_padded_tag_and_colons_in_message() {
        let l = parse_line("01-02 03:04:05.006 10 11 E Tag     : a: b: c").unwrap();
        assert_eq!(l.tag, "Tag");
        assert_eq!(l.msg, "a: b: c");
    }

    #[test]
    fn parses_tag_with_spaces_and_empty_message() {
        let l = parse_line("01-02 03:04:05.006   10   11 W Some Tag:").unwrap();
        assert_eq!(l.tag, "Some Tag");
        assert_eq!(l.msg, "");
        let l = parse_line("01-02 03:04:05.006   10   11 D Tag: ").unwrap();
        assert_eq!(l.msg, "");
    }

    #[test]
    fn assert_level_counts_as_fatal() {
        assert_eq!(parse_line("01-02 03:04:05.006 1 1 A libc: x").unwrap().level, 'F');
    }

    #[test]
    fn rejects_other_lines() {
        assert!(parse_line("--------- beginning of main").is_none());
        assert!(parse_line("").is_none());
        assert!(parse_line("01-02 03:04:05.006 x 11 I T: m").is_none());
        assert!(parse_line("01-02 03:04:05.006 1 11 Q T: m").is_none());
        assert!(parse_line("ünïcødé ünïcødé ünïcødé").is_none());
    }

    #[test]
    fn parses_ps() {
        let text = "PID NAME\n1 init\n  842 system_server\n12345 com.example.app:remote\n";
        assert_eq!(
            parse_ps(text),
            vec![(1, "init".into()), (842, "system_server".into()), (12345, "com.example.app:remote".into())]
        );
    }

    #[test]
    fn parses_old_ps() {
        let text = "USER     PID   PPID  VSIZE  RSS     WCHAN    PC         NAME\n\
                    root      1     0     1234   567   SyS_epoll_ 00000000 S /init\n\
                    u0_a12    4321  300   99999  8888  ffffffff 00000000 S com.example.app\n";
        assert_eq!(parse_ps(text), vec![(1, "/init".into()), (4321, "com.example.app".into())]);
    }

    #[test]
    fn parses_ps_without_header() {
        assert!(parse_ps("").is_empty());
        assert!(parse_ps("/system/bin/sh: ps: not found").is_empty());
    }

    #[test]
    fn parses_start_proc() {
        assert_eq!(
            parse_start_proc("Start proc 12345:com.example.app/u0a123 for activity {com.example.app/.Main}"),
            Some((12345, "com.example.app".into()))
        );
        assert_eq!(
            parse_start_proc("Start proc 99:com.example.app:remote/u0a1 for service"),
            Some((99, "com.example.app:remote".into()))
        );
        assert_eq!(parse_start_proc("Killing 123:com.x/u0a1"), None);
    }
}
