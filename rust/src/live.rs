use super::*;
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    thread,
    time::Instant,
};
use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, Networks, Process, ProcessRefreshKind, ProcessesToUpdate,
    RefreshKind, System,
};

pub const WATCH: &str = "machine.watch";
pub const STATS: &str = "stats";
pub const LEASE_MS: u64 = 60 * 1000;
pub const WATCH_WINDOW_MS: u64 = 5 * 60 * 1000;
pub const RESERVE_FLOOR: u64 = LIMIT / 10;
pub const TICK_MS: u64 = 2 * 1000;
const BLOCK: u64 = 30;
const PUT_TIMEOUT: Duration = Duration::from_secs(2);
const FIRST_READING: Duration = Duration::from_millis(250);
const BOOT_SLACK_MS: u64 = 5 * 1000;
const MAX_CORES: usize = 256;
const MAX_PROCESSES: usize = 20;
const MAX_NAME: usize = 64;
const MAX_TEXT_MEMBER: usize = 128;
const MAX_FILE: u64 = 256 * 1024;
const LEASE_FILE: &str = "live-lease";
const BOOT_FILE: &str = "machine-boot";

fn read_number(path: &Path) -> Option<u64> {
    String::from_utf8(read_private(path, 32).ok()?)
        .ok()?
        .parse()
        .ok()
}

pub fn only_watches(chunk: &Chunk) -> bool {
    chunk.total == 1
        && records(&chunk.data)
            .is_ok_and(|list| !list.is_empty() && list.iter().all(|r| record_type(r) == WATCH))
}

pub fn watched(dir: &Path, sent_at: u64, now_ms: u64) {
    if now_ms.abs_diff(sent_at) > WATCH_WINDOW_MS {
        return;
    }
    if let Err(error) = replace_private(dir, LEASE_FILE, (now_ms + LEASE_MS).to_string().as_bytes())
    {
        eprintln!("straps-message-client: live lease not saved: {error}");
    }
}

pub fn lease_left(dir: &Path, now_ms: u64) -> Option<u64> {
    read_number(&dir.join(LEASE_FILE))?
        .checked_sub(now_ms)
        .filter(|left| (1..=LEASE_MS).contains(left))
}

pub fn steady_boot(dir: &Path, boot_ms: u64) -> u64 {
    match read_number(&dir.join(BOOT_FILE)) {
        Some(saved) if saved.abs_diff(boot_ms) < BOOT_SLACK_MS => saved,
        _ => {
            let _ = replace_private(dir, BOOT_FILE, boot_ms.to_string().as_bytes());
            boot_ms
        }
    }
}

fn text(value: Option<String>, limit: usize) -> String {
    let clean: String = value
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cut(clean.trim(), limit).into()
}

pub fn describe(dir: &Path) -> serde_json::Value {
    let system = System::new_with_specifics(
        RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing())
            .with_memory(MemoryRefreshKind::nothing().with_ram()),
    );
    serde_json::json!({
        "os": text(System::long_os_version(), MAX_TEXT_MEMBER),
        "kernel": text(System::kernel_version(), MAX_TEXT_MEMBER),
        "arch": text(Some(System::cpu_arch()), MAX_TEXT_MEMBER),
        "cpu": text(system.cpus().first().map(|cpu| cpu.brand().to_owned()), MAX_TEXT_MEMBER),
        "cores": system.cpus().len(),
        "memory": system.total_memory(),
        "boot": steady_boot(dir, System::boot_time() * 1000),
    })
}

pub fn affordable(state: &State) -> u64 {
    (LIMIT - state.reservations).saturating_sub(RESERVE_FLOOR)
}

pub struct Block {
    pub n: u64,
    pub base: u64,
    pub count: u64,
}

pub fn reserve_block(
    store: &impl Save,
    state: &mut State,
    now_ms: u64,
    left: u64,
) -> Result<Option<Block>> {
    let count = BLOCK.min(left / TICK_MS).min(affordable(state));
    let Some(n) = slot_number(state, STATS).filter(|_| count > 0) else {
        return Ok(None);
    };
    let previous = state
        .slots
        .get(STATS)
        .map(|slot| slot.sent_at)
        .max(state.section_sent_at.get(STATS).copied());
    let base = previous.map_or(now_ms, |previous| now_ms.max(previous.saturating_add(1)));
    let last = base + count - 1;
    state.reservations += count;
    state.slots.insert(
        STATS.into(),
        Slot {
            n,
            digest: "0".repeat(64),
            id: "0".repeat(32),
            envelope: String::new(),
            encrypted_ms: now_ms,
            written_ms: 0,
            sent_at: last,
        },
    );
    remember_sent_at(state, STATS, last);
    store.save(state)?;
    Ok(Some(Block { n, base, count }))
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub pid: i32,
    pub thread: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Roots {
    roots: Vec<Root>,
}

#[derive(Deserialize)]
struct Registered {
    instances: Vec<Instance>,
}

fn roots_file(dir: &Path, instance: &str) -> PathBuf {
    dir.join(format!("roots-{instance}.json"))
}

fn instance_roots(dir: &Path, instance: &str) -> Vec<Root> {
    read_private(&roots_file(dir, instance), MAX_FILE)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Roots>(&bytes).ok())
        .map(|file| file.roots)
        .unwrap_or_default()
        .into_iter()
        .filter(|root| root.pid > 1 && valid_hex(&root.thread, 32))
        .collect()
}

pub fn remove_dead_roots(dir: &Path, instances: &[Instance], stat: &dyn Fn(i32) -> Option<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let owner = name
            .to_str()
            .and_then(|name| name.strip_prefix("roots-")?.split('.').next());
        if owner.is_some_and(|id| !instances.iter().any(|i| i.id == id && alive(i, stat))) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    pub pid: i32,
    pub parent: i32,
    pub group: i32,
    pub name: String,
    pub cpu: u64,
    pub memory: u64,
}

pub struct Owned {
    pub instance: i32,
    pub root: Root,
}

pub fn owned_processes(roots: &[Owned], running: &[Running]) -> Vec<(String, Running)> {
    let by_pid: HashMap<i32, &Running> = running.iter().map(|p| (p.pid, p)).collect();
    let mut children: HashMap<i32, Vec<&Running>> = HashMap::new();
    for process in running {
        children.entry(process.parent).or_default().push(process);
    }
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for Owned { instance, root } in roots {
        let leader = by_pid.get(&root.pid);
        if leader.is_some_and(|leader| leader.parent != *instance) {
            continue;
        }
        let mut queue: Vec<&Running> = running.iter().filter(|p| p.group == root.pid).collect();
        queue.extend(leader);
        while let Some(process) = queue.pop() {
            if seen.insert(process.pid) {
                list.push((root.thread.clone(), process.clone()));
                queue.extend(children.get(&process.pid).into_iter().flatten());
            }
        }
    }
    list
}

pub fn busiest(mut owned: Vec<(String, Running)>) -> (serde_json::Value, usize) {
    owned.sort_by(|(_, a), (_, b)| (b.cpu, b.memory, a.pid).cmp(&(a.cpu, a.memory, b.pid)));
    let left_out = owned.len().saturating_sub(MAX_PROCESSES);
    owned.truncate(MAX_PROCESSES);
    let mut sessions: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
    for (thread, process) in owned {
        let entry = serde_json::json!({
            "pid": process.pid,
            "name": process.name,
            "cpu": process.cpu,
            "memory": process.memory,
        });
        match sessions.iter_mut().find(|(listed, _)| *listed == thread) {
            Some((_, processes)) => processes.push(entry),
            None => sessions.push((thread, vec![entry])),
        }
    }
    let list = sessions
        .into_iter()
        .map(|(thread, processes)| serde_json::json!({"thread": thread, "processes": processes}))
        .collect();
    (list, left_out)
}

fn physical(name: &str) -> bool {
    if cfg!(target_os = "macos") {
        name.starts_with("en")
    } else {
        Path::new("/sys/class/net")
            .join(name)
            .join("device")
            .exists()
    }
}

pub fn counted<'a>(names: &[&'a str], physical: &dyn Fn(&str) -> bool) -> Vec<&'a str> {
    let real: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| physical(name))
        .collect();
    if real.is_empty() {
        names
            .iter()
            .copied()
            .filter(|name| *name != "lo" && *name != "lo0")
            .collect()
    } else {
        real
    }
}

pub fn network_rates(read: &[(u64, u64)], elapsed: Duration) -> serde_json::Value {
    let received = read.iter().map(|(received, _)| received).sum();
    let sent = read.iter().map(|(_, sent)| sent).sum();
    serde_json::json!({"rx": per_second(received, elapsed), "tx": per_second(sent, elapsed)})
}

pub fn per_second(bytes: u64, elapsed: Duration) -> u64 {
    (bytes as f64 / elapsed.as_secs_f64().max(0.001)).round() as u64
}

fn percent(value: f32) -> u64 {
    value.clamp(0.0, 100.0).round() as u64
}

fn hundredths(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn running(pid: i32, process: &Process) -> Running {
    Running {
        pid,
        parent: process.parent().map_or(0, |parent| parent.as_u32() as i32),
        group: unsafe { libc::getpgid(pid) },
        name: text(
            Some(process.name().to_string_lossy().into_owned()),
            MAX_NAME,
        ),
        cpu: process.cpu_usage().max(0.0).round() as u64,
        memory: process.memory(),
    }
}

#[cfg(target_os = "macos")]
fn current_name(pid: i32) -> Option<String> {
    let mut buffer = [0u8; 256];
    let length = unsafe { libc::proc_name(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    Some(String::from_utf8_lossy(&buffer[..length]).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn current_name(pid: i32) -> Option<String> {
    let name = fs::read(format!("/proc/{pid}/comm")).ok()?;
    Some(String::from_utf8_lossy(&name).into_owned())
}

struct Sampler {
    dir: PathBuf,
    system: System,
    networks: Networks,
    read: Instant,
    stamp: Option<(u64, i64, i64)>,
    instances: Vec<Instance>,
}

impl Sampler {
    fn new(dir: &Path) -> Self {
        let mut sampler = Self {
            dir: dir.into(),
            system: System::new(),
            networks: Networks::new_with_refreshed_list(),
            read: Instant::now(),
            stamp: None,
            instances: Vec::new(),
        };
        sampler.refresh();
        sampler
    }

    fn refresh(&mut self) {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cpu()
                .with_memory(),
        );
    }

    fn roots(&mut self) -> Vec<Owned> {
        let path = self.dir.join("state.json");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            let stamp = (meta.ino(), meta.mtime(), meta.mtime_nsec());
            if self.stamp != Some(stamp)
                && let Some(state) = read_private(&path, STATE_LIMIT)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Registered>(&bytes).ok())
            {
                self.stamp = Some(stamp);
                self.instances = state.instances;
            }
        }
        self.instances
            .iter()
            .filter(|instance| alive(instance, &proc_stat))
            .flat_map(|instance| {
                instance_roots(&self.dir, &instance.id)
                    .into_iter()
                    .map(|root| Owned {
                        instance: instance.pid,
                        root,
                    })
            })
            .collect()
    }

    fn sample(&mut self, now_ms: u64) -> Object {
        self.refresh();
        self.networks.refresh(true);
        let elapsed = self.read.elapsed();
        self.read = Instant::now();
        let names: Vec<&str> = self.networks.keys().map(String::as_str).collect();
        let read: Vec<(u64, u64)> = counted(&names, &physical)
            .iter()
            .filter_map(|name| self.networks.get(*name))
            .map(|data| (data.received(), data.transmitted()))
            .collect();
        let roots = self.roots();
        let (sessions, left_out) = if roots.is_empty() {
            busiest(Vec::new())
        } else {
            let list: Vec<Running> = self
                .system
                .processes()
                .iter()
                .map(|(pid, process)| running(pid.as_u32() as i32, process))
                .collect();
            let mut owned = owned_processes(&roots, &list);
            for (_, process) in &mut owned {
                if let Some(name) = current_name(process.pid)
                    && unsafe { libc::getpgid(process.pid) } == process.group
                {
                    process.name = text(Some(name), MAX_NAME);
                }
            }
            busiest(owned)
        };
        let load = System::load_average();
        let cores: Vec<u64> = self
            .system
            .cpus()
            .iter()
            .take(MAX_CORES)
            .map(|cpu| percent(cpu.cpu_usage()))
            .collect();
        object(serde_json::json!({
            "at": now_ms,
            "cpu": percent(self.system.global_cpu_usage()),
            "cores": cores,
            "load": [hundredths(load.one), hundredths(load.five), hundredths(load.fifteen)],
            "memory": {"used": self.system.used_memory(), "total": self.system.total_memory()},
            "swap": {"used": self.system.used_swap(), "total": self.system.total_swap()},
            "network": network_rates(&read, elapsed),
            "sessions": sessions,
            "cut": left_out,
        }))
    }
}

pub fn until_closed(mut input: impl Read + Send + 'static) -> Receiver<()> {
    let (open, closed) = channel();
    thread::spawn(move || {
        let _ = std::io::copy(&mut input, &mut std::io::sink());
        drop(open);
    });
    closed
}

fn closed(input: &Receiver<()>, wait: Duration) -> bool {
    input.recv_timeout(wait) != Err(RecvTimeoutError::Timeout)
}

#[derive(Default)]
struct Writes {
    accepted: bool,
    failures: u32,
    error: String,
}

impl Writes {
    fn accept(&mut self) {
        self.accepted = true;
        self.failures = 0;
    }

    fn fail(&mut self, error: String) {
        self.failures += 1;
        self.error = error;
    }

    fn end(self) -> Result<serde_json::Value> {
        if self.failures > 1 || (self.failures == 1 && !self.accepted) {
            return failed(self.error);
        }
        ended()
    }
}

fn ended() -> Result<serde_json::Value> {
    Ok(serde_json::json!({"status": "ended"}))
}

fn failed(error: String) -> Result<serde_json::Value> {
    Ok(serde_json::json!({"status": "failed", "error": error}))
}

fn publish<R: Relay>(
    relay: &mut R,
    pairing: &Pairing,
    n: u64,
    sent_at: u64,
    body: Object,
) -> Result<Result<u16>> {
    let id = random(16)?;
    let section = Section {
        name: STATS.into(),
        sent_at,
        body,
    };
    let envelope = encode_section(
        &key_from_hex(&pairing.send.key)?,
        &pairing.context(&id, true),
        &section,
    )?;
    Ok(relay.put_slot(n, &id, &envelope))
}

pub fn run<R: Relay>(
    dir: &Path,
    input: &Receiver<()>,
    connect: impl Fn(&Pairing) -> Result<R>,
) -> Result<serde_json::Value> {
    private(dir, true)?;
    let dir = fs::canonicalize(dir)?;
    let lock = open_private(&dir.join("live.lock"))?;
    if lock.try_lock_exclusive().is_err() {
        return Ok(serde_json::json!({"status": "busy"}));
    }
    let mut sampler = Sampler::new(&dir);
    if closed(input, FIRST_READING) {
        return ended();
    }
    let mut due = Instant::now();
    let mut writes = Writes::default();
    loop {
        let (block, pairing) = {
            let store = Store::open(&dir)?;
            let mut state = store.load()?;
            if state.pairing.role != "editor" {
                return Err("live requires the editor pairing".into());
            }
            let now = now_ms()?;
            let Some(left) = lease_left(&dir, now).filter(|_| !closed(input, Duration::ZERO))
            else {
                return writes.end();
            };
            remove_dead_roots(&dir, &state.instances, &proc_stat);
            let Some(block) = reserve_block(&store, &mut state, now, left)? else {
                return writes.end();
            };
            (block, state.pairing)
        };
        let mut relay = connect(&pairing)?;
        for index in 0..block.count {
            if closed(input, due.saturating_duration_since(Instant::now())) {
                return writes.end();
            }
            due = Instant::now() + Duration::from_millis(TICK_MS);
            let now = now_ms()?;
            if lease_left(&dir, now).is_none() {
                return writes.end();
            }
            let body = sampler.sample(now);
            match publish(&mut relay, &pairing, block.n, block.base + index, body)? {
                Ok(204) => writes.accept(),
                Ok(status) => {
                    let error = format!("relay slot write returned {status}");
                    if matches!(status, 401 | 404 | 405) {
                        return failed(error);
                    }
                    writes.fail(error);
                }
                Err(error) => writes.fail(error.to_string()),
            }
        }
        if closed(input, due.saturating_duration_since(Instant::now())) {
            return writes.end();
        }
    }
}

pub fn connect(pairing: &Pairing) -> Result<Http> {
    Ok(Http {
        client: http_client(PUT_TIMEOUT)?,
        pairing: pairing.clone(),
    })
}

pub fn command(dir: &Path) -> Result<serde_json::Value> {
    run(dir, &until_closed(std::io::stdin()), connect)
}
