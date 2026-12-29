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
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Lines kept for the window. It keeps as many itself, so this only has to
/// cover what arrives while it isn't reading, like while a menu is open.
const MAX_LINES: usize = 100_000;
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

/// One logcat line. Field names are one letter: there can be a lot of them.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Line {
    /// The [`Stream`] it came from.
    #[serde(rename = "d")]
    pub dev: u16,
    /// `MM-DD hh:mm:ss.mmm` as the phone printed it.
    #[serde(rename = "w")]
    pub time: String,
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
    /// Time of the last line, to resume from after a reconnect.
    last_time: Option<String>,
    /// Hashes of the lines with that time, so resuming doesn't repeat them.
    last_keys: HashSet<u64>,
    /// While resuming: skip lines up to this time that were seen already.
    resume_from: Option<String>,
    /// Pids of lines that weren't in `procs`, already asked about, so a process
    /// that ended before it could be listed doesn't keep asking.
    asked: HashSet<u32>,
}

#[derive(Default)]
struct Buffer {
    lines: VecDeque<Line>,
    /// Number of lines ever added, so the window can fetch only new ones.
    total: u64,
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
        })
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
                    streams.push(Stream {
                        id,
                        serialno: serialno.to_string(),
                        watched: false,
                        generation: 0,
                        status: Status::Stopped,
                        child: None,
                        procs: HashMap::new(),
                        old_ps: false,
                        last_time: None,
                        last_keys: HashSet::new(),
                        resume_from: None,
                        asked: HashSet::new(),
                    });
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
            let (serialno, since) = {
                let mut streams = self.streams.lock().unwrap();
                let s = &mut streams[id as usize];
                if s.generation != generation {
                    return;
                }
                s.resume_from = s.last_time.clone();
                (s.serialno.clone(), s.last_time.clone())
            };
            let Some((adb, serial)) = self.resolve(&serialno) else {
                self.set_status(id, generation, Status::Waiting);
                thread::sleep(RETRY);
                continue;
            };
            let since = since.unwrap_or_else(|| FIRST_LINES.to_string());
            let mut child = match adb.spawn(&["-s", &serial, "logcat", "-v", "threadtime", "-T", &since]) {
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
        let line = match parse_line(raw) {
            Some(mut l) => {
                l.dev = id;
                l
            }
            None => Line {
                dev: id,
                time: s.last_time.clone().unwrap_or_default(),
                pid: 0,
                tid: 0,
                level: '?',
                tag: String::new(),
                msg: raw.to_string(),
            },
        };
        let key = {
            let mut h = DefaultHasher::new();
            raw.hash(&mut h);
            h.finish()
        };
        if let Some(from) = &s.resume_from {
            if line.time < *from || (line.time == *from && s.last_keys.contains(&key)) {
                return; // sent before the reconnect
            }
            if line.time > *from {
                s.resume_from = None;
            }
        }
        if s.last_time.as_deref() != Some(line.time.as_str()) {
            s.last_time = Some(line.time.clone());
            s.last_keys.clear();
        }
        s.last_keys.insert(key);
        let mut started = false;
        if line.tag == "ActivityManager" {
            if let Some((pid, name)) = parse_start_proc(&line.msg) {
                s.procs.insert(pid, name);
                started = true;
            }
        }
        let unknown = line.pid != 0 && !s.procs.contains_key(&line.pid) && s.asked.insert(line.pid);
        if s.asked.len() > MAX_PROCS {
            s.asked.clear();
        }
        drop(streams);
        if started {
            self.procs_changed();
        }
        if unknown {
            self.want_procs();
        }

        let mut buf = self.buf.lock().unwrap();
        if buf.lines.len() >= MAX_LINES {
            buf.lines.pop_front();
        }
        buf.lines.push_back(line);
        buf.total += 1;
        drop(buf);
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
                adb.run(&["-s", &serial, "shell", cmd], Duration::from_secs(5)).map(|out| parse_ps(&out.text))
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

/// Splits off the first whitespace-separated word.
fn word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let end = s.find(char::is_whitespace)?;
    Some((&s[..end], &s[end..]))
}

/// Parses a `logcat -v threadtime` line:
/// `11-29 14:24:01.123  1234  1250 I ActivityManager: Start proc ...`.
pub fn parse_line(raw: &str) -> Option<Line> {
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
            id: 0,
            serialno: "test".into(),
            watched: true,
            generation: 1,
            status: Status::Streaming,
            child: None,
            procs: HashMap::new(),
            old_ps: false,
            last_time: None,
            last_keys: HashSet::new(),
            resume_from: None,
            asked: HashSet::new(),
        });
        l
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
