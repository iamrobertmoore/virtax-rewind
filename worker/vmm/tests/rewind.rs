//! A machine put back to a state it had, where it is, looked over whole: every
//! byte of its memory, every field of its state, its disk, its net and what it
//! sees from inside; and what that takes beside starting another machine from
//! the same state.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use virtax_host_module::{Control, MemoryLayerName, MemoryName, Region, Revert};
use virtax_machine::{
    Block, BlockName, Blocks, Boot, By, Bytes, Machine, MachineAddress, MachineId, Most, Net,
    NetName, VolumeName,
};
use virtax_storage::storage_server::{self, StorageServer};
use virtax_storage::vhost;
use virtax_storage::{AttachAnswer, AttachRequest, DetachAnswer, DetachRequest};
use virtax_vmm::fitting::{self, Fittings, Largest, Tap, TapName};
use virtax_vmm::proto::saved;
use virtax_vmm::storage::Storage;
use virtax_vmm::vm::memory::Onto;
use virtax_vmm::vm::testing::{Undone, leave, planted};
use virtax_vmm::vm::{Backing, Beginning, Ending, NotRewound, Setup, Vm};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryRegion};

const UP: &str = "virtax-guest: up";
/// The disk is mounted read-only and what the machine writes goes to memory,
/// as a machine whose disk is not to be undone has it.
const COMMAND_LINE: &str =
    "console=ttyS0 root=/dev/vda ro init=/init panic=-1 virtax_address=10.99.0.2";
const PAGE: usize = 4096;

fn wanted(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn number(name: &str, otherwise: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(otherwise)
}

struct FileBlock {
    file: Arc<File>,
    size: u64,
}

impl vhost::Block for FileBlock {
    type Error = std::io::Error;

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, at: u64, into: &mut [u8]) -> std::io::Result<()> {
        self.file.read_exact_at(into, at)
    }

    fn write(&self, at: u64, data: &[u8]) -> std::io::Result<()> {
        self.file.write_all_at(data, at)
    }

    fn write_zeroes(&self, at: u64, len: u64) -> std::io::Result<()> {
        let zeroes = vec![0u8; usize::try_from(len).map_err(std::io::Error::other)?];
        self.file.write_all_at(&zeroes, at)
    }

    fn discard(&self, _at: u64, _len: u64) -> std::io::Result<()> {
        Ok(())
    }

    fn flush(&self) -> std::io::Result<()> {
        self.file.sync_data()
    }
}

struct Plenty;

impl vhost::Room for Plenty {
    fn free(&self) -> std::io::Result<vhost::Free> {
        Ok(vhost::Free {
            free: 1 << 40,
            total: 1 << 40,
        })
    }
}

/// A storage server that serves each of its volumes from a file, on the
/// socket the vmm looks for it at, once attached.
#[derive(Clone)]
struct Served {
    files: Arc<BTreeMap<String, Arc<File>>>,
    vhost: PathBuf,
    watcher: Arc<vhost::Watcher>,
    listening: Arc<Mutex<BTreeMap<String, ()>>>,
}

impl Served {
    fn listen(&self, volume: &str) {
        let socket = virtax_vmm::storage::socket(&self.vhost, &VolumeName::from(volume));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("the stand-in listens");
        let file = self.files[volume].clone();
        let size = file.metadata().expect("the disk is there").len();
        let (watcher, volume) = (self.watcher.clone(), volume.to_owned());
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let block = Arc::new(FileBlock {
                    file: file.clone(),
                    size,
                });
                let mapped = Arc::new(vhost::Mapped::default());
                let around = vhost::Around {
                    channel: &vhost::Channel::default(),
                    watcher: &watcher,
                    volume: &volume,
                    mapped: &mapped,
                };
                let _ = vhost::serve(stream, block, [7; vhost::ID_BYTES], 2, around);
            }
        });
    }
}

#[tonic::async_trait]
impl storage_server::Storage for Served {
    async fn attach(
        &self,
        request: Request<AttachRequest>,
    ) -> Result<Response<AttachAnswer>, Status> {
        let volume = request.into_inner().volume;
        if !self.files.contains_key(&volume) {
            return Err(Status::not_found("no such volume"));
        }
        let first = self
            .listening
            .lock()
            .expect("the lock is not poisoned")
            .insert(volume.clone(), ())
            .is_none();
        if first {
            let served = self.clone();
            let named = volume.clone();
            tokio::task::spawn_blocking(move || served.listen(&named))
                .await
                .expect("the try is set up");
        }
        Ok(Response::new(AttachAnswer {
            attached: volume,
            ..Default::default()
        }))
    }

    async fn detach(
        &self,
        request: Request<DetachRequest>,
    ) -> Result<Response<DetachAnswer>, Status> {
        Ok(Response::new(DetachAnswer {
            detached: request.into_inner().volume,
            ..Default::default()
        }))
    }
}

#[derive(Clone)]
struct Console(Arc<Mutex<String>>);

impl Console {
    fn open() -> (Self, virtax_vmm::vm::serial::Output) {
        let (out, mut written) = virtax_vmm::vm::serial::output();
        let seen = Arc::new(Mutex::new(String::new()));
        let filling = seen.clone();
        tokio::spawn(async move {
            while let Some(bytes) = written.recv().await {
                filling
                    .lock()
                    .expect("the lock is not poisoned")
                    .push_str(&String::from_utf8_lossy(&bytes));
            }
        });
        (Self(seen), out)
    }

    async fn wait(&self, wanted: &str) {
        let until = Instant::now() + Duration::from_secs(60);
        while !self
            .0
            .lock()
            .expect("the lock is not poisoned")
            .contains(wanted)
        {
            if Instant::now() >= until {
                let seen = self.0.lock().expect("the lock is not poisoned").clone();
                let tail: String = seen
                    .chars()
                    .rev()
                    .take(3000)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                panic!("the machine never said {wanted:?}; its console ends with:\n{tail}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn type_line(vm: &Vm, line: &str) {
    let line = format!("{line}\n");
    let mut rest = line.as_bytes();
    while !rest.is_empty() {
        rest = &rest[vm.type_in(rest)..];
        if !rest.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

impl Console {
    /// What the machine says after `mark`, which it is made to say.
    async fn answer(&self, vm: &Vm, mark: &str, command: &str) -> String {
        type_line(
            vm,
            &format!("echo \"virtax-try: {mark}-$((40 + 2)) $({command})\""),
        )
        .await;
        let wanted = format!("virtax-try: {mark}-42 ");
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            {
                let seen = self.0.lock().expect("the lock is not poisoned");
                if let Some(at) = seen.find(&wanted)
                    && let Some(end) = seen[at..].find('\n')
                {
                    return seen[at + wanted.len()..at + end].trim().to_owned();
                }
                assert!(
                    Instant::now() < until,
                    "the machine never answered {mark}; its console ends with:\n{}",
                    &seen[seen.len().saturating_sub(2000)..]
                );
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// What every machine of a try is made of.
struct Bed {
    storage: Storage,
    machine: Machine,
    fittings: Fittings,
    control: Control,
    disk: PathBuf,
    stop: CancellationToken,
    _directory: tempfile::TempDir,
}

const SIZE_MIB: usize = 1024;

impl Bed {
    async fn make() -> Self {
        Self::of(number("VIRTAX_TRY_CPUS", 2)).await
    }

    async fn of(cpus: usize) -> Self {
        Self::at(cpus, wanted("VIRTAX_TRY_TAP"), "10.99.0.2").await
    }

    async fn at(cpus: usize, tap: String, address: &str) -> Self {
        let size = (number("VIRTAX_TRY_MEMORY_MIB", SIZE_MIB) as u64) << 20;
        let directory = tempfile::tempdir().expect("a directory");
        let volume = "virtax-try-rewind";
        let disk = directory.path().join("root.img");
        std::fs::copy(wanted("VIRTAX_TRY_ROOT"), &disk).expect("the root is copied");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .expect("the disk opens");
        let vhost = directory.path().join("vhost");
        std::fs::create_dir(&vhost).expect("the try is set up");
        let served = Served {
            files: Arc::new(BTreeMap::from([(volume.to_owned(), Arc::new(file))])),
            vhost,
            watcher: vhost::Watcher::start(Arc::new(Plenty), vhost::BUDGET).expect("a watcher"),
            listening: Arc::default(),
        };
        let stop = CancellationToken::new();
        let socket = directory.path().join("blocks.sock");
        {
            let (socket, stop) = (socket.clone(), stop.clone());
            let router = Server::builder().add_service(StorageServer::new(served));
            tokio::spawn(async move { virtax_program::serve_unix(router, &socket, stop).await });
        }
        while !socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let first = Block {
            name: BlockName::from("root"),
            volume: VolumeName::from(volume),
        };
        let cpus = u32::try_from(cpus).expect("a few processors");
        Self {
            storage: Storage::new(&socket, tokio::runtime::Handle::current()),
            machine: Machine {
                id: MachineId::from("virtax-try-rewind"),
                cpus,
                memory: Bytes(size),
                most: Most {
                    cpus,
                    memory: Bytes(size),
                },
                boot: Boot {
                    by: By::Kernel,
                    block: first.name.clone(),
                },
                blocks: Blocks {
                    first,
                    rest: Vec::new(),
                },
                nets: vec![Net {
                    name: NetName::from("eth0"),
                    address: MachineAddress::from(address),
                }],
            },
            fittings: Fittings {
                interrupt_controller: fitting::InterruptController::GicV3,
                seen: None,
                boot: fitting::Boot::Kernel {
                    kernel: wanted("VIRTAX_TRY_KERNEL").into(),
                    command_line: COMMAND_LINE.into(),
                    initramfs: None,
                },
                taps: std::iter::once((
                    NetName::from("eth0"),
                    Tap {
                        tap: TapName::from(tap),
                        largest: Largest::USUAL,
                    },
                ))
                .collect(),
                memory: None,
                files: Default::default(),
                state: None,
                assets: None,
            },
            control: Control::open().expect("the host module is loaded"),
            disk,
            stop,
            _directory: directory,
        }
    }

    fn region(&self, over: &[MemoryLayerName], name: &str) -> (Region, MemoryName) {
        let name = format!("virtax-try-{}-{name}", std::process::id());
        let region = self
            .control
            .create(self.machine.memory, over, &layer(&format!("{name}-own")))
            .expect("the module answers create")
            .expect("the layers exist");
        let memory = MemoryName::try_from(name).expect("a valid memory name");
        self.control
            .map(&region.name, &memory, Bytes(0))
            .expect("the module answers map")
            .expect("the region exists");
        (region, memory)
    }

    fn start(
        &self,
        memory: MemoryName,
        out: virtax_vmm::vm::serial::Output,
        beginning: Beginning<'_>,
        paused: bool,
    ) -> Vm {
        let (endings, _ended) = mpsc::unbounded_channel::<Ending>();
        let setup = Setup {
            machine: &self.machine,
            fittings: &self.fittings,
            memory: &Backing::Module(memory),
            storage: &self.storage,
            assets: None,
            out,
            endings,
        };
        match paused {
            true => Vm::start_paused(setup, beginning),
            false => Vm::start(setup, beginning),
        }
        .expect("the machine starts")
    }

    /// A machine booted, with a mark in its memory it can be asked for.
    async fn booted(&self) -> (Vm, Console, Region) {
        let (region, memory) = self.region(&[], "first");
        let (console, out) = Console::open();
        let vm = tokio::task::block_in_place(|| self.start(memory, out, Beginning::Boot, false));
        console.wait(UP).await;
        let said = console
            .answer(
                &vm,
                "ready",
                "mount -t tmpfs tmpfs /tmp && dd if=/dev/urandom of=/tmp/kept bs=1M count=32 2>/dev/null && echo then >/tmp/mark && cat /tmp/mark",
            )
            .await;
        assert_eq!(said, "then");
        (vm, console, region)
    }
}

impl Drop for Bed {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn layer(name: &str) -> MemoryLayerName {
    MemoryLayerName::try_from(name.to_owned()).expect("a valid layer name")
}

/// A point of a machine: its state, a copy of every byte of its memory, and
/// the layer that keeps it.
struct Point {
    state: saved::State,
    memory: Vec<(GuestAddress, Vec<u8>)>,
    layer: MemoryLayerName,
    /// The layer the machine writes to since.
    own: [MemoryLayerName; 1],
}

/// Takes a point of the machine, held; it stays held.
fn point(bed: &Bed, vm: &Vm, region: &Region) -> Point {
    let state = vm.save().expect("the state is taken");
    let own = layer(&format!("{}.next", region.chain.own));
    let frozen = bed
        .control
        .freeze(&region.name, &own)
        .expect("the module answers freeze")
        .expect("the region is frozen");
    drop(frozen);
    let memory = vm
        .memory_for_tests()
        .iter()
        .map(|stretch| {
            let mut copy = vec![0; usize::try_from(stretch.len()).expect("it fits")];
            // SAFETY: the stretch is mapped for as long as the machine lives,
            // and nothing writes to it while the machine is held.
            unsafe {
                std::ptr::copy_nonoverlapping(stretch.as_ptr(), copy.as_mut_ptr(), copy.len());
            }
            (stretch.start_addr(), copy)
        })
        .collect();
    Point {
        state,
        memory,
        layer: region.chain.own.clone(),
        own: [own],
    }
}

/// The pages of the machine's memory that are not what they were at `point`,
/// every byte compared.
fn pages_other(vm: &Vm, point: &Point) -> Vec<u64> {
    const PART: usize = 32 << 20;
    let mut other: Vec<u64> = std::thread::scope(|scope| {
        let looking: Vec<_> = vm
            .memory_for_tests()
            .iter()
            .zip(&point.memory)
            .flat_map(|(stretch, (at, then))| {
                assert_eq!(stretch.start_addr(), *at);
                let base = stretch.as_ptr().addr();
                then.chunks(PART).enumerate().map(move |(index, then)| {
                    let offset = index * PART;
                    (base + offset, at.0 + offset as u64, then)
                })
            })
            .collect::<Vec<_>>()
            .chunks(8)
            .map(<[_]>::to_vec)
            .map(|parts| {
                scope.spawn(move || {
                    let mut other = Vec::new();
                    for (now, at, then) in parts {
                        // SAFETY: as where the copy was taken.
                        let now =
                            unsafe { std::slice::from_raw_parts(now as *const u8, then.len()) };
                        if now == then {
                            continue;
                        }
                        for (index, (now, then)) in
                            now.chunks(PAGE).zip(then.chunks(PAGE)).enumerate()
                        {
                            if now != then {
                                other.push(at + (index * PAGE) as u64);
                            }
                        }
                    }
                    other
                })
            })
            .collect();
        looking
            .into_iter()
            .flat_map(|looking| looking.join().expect("the look ends"))
            .collect()
    });
    other.sort_unstable();
    other
}

const TSC: u32 = 0x10;
/// Hyper-V's count of the machine's time, in 100 ns, and of the time KVM ran
/// the processor: KVM reads both off its own clocks, whether or not the
/// machine uses them.
const REFERENCE_COUNT: u32 = 0x4000_0020;
const RUN_TIME: u32 = 0x4000_0010;
/// The local APIC's current count, which counts on by itself.
const CURRENT_COUNT: std::ops::Range<usize> = 0x390..0x394;
const PRIORITY: std::ops::Range<usize> = 0xa0..0xa4;
/// How a written page is undone here: VIRTAX_TRY_REVERT is copy, as nearly
/// every rewind of the worker has it, or drop.
fn how() -> Revert {
    match std::env::var("VIRTAX_TRY_REVERT").as_deref() {
        Ok("drop") => Revert::Drop,
        _ => Revert::Copy,
    }
}

/// The special registers, with the type of a segment marked unusable left
/// out: KVM sets the accessed bit of each segment it is given, and nothing
/// reads the type of one that cannot be used.
fn segments(sregs: &[u8]) -> Vec<u8> {
    const SEGMENT: usize = 24;
    const SEGMENTS: usize = 8;
    const TYPE: usize = 14;
    const UNUSABLE: usize = 22;
    let mut sregs = sregs.to_vec();
    for segment in sregs.chunks_mut(SEGMENT).take(SEGMENTS) {
        if segment[UNUSABLE] == 1 {
            segment[TYPE] = 0;
        }
    }
    sregs
}

/// The processor priority a local APIC's task priority and its interrupts in
/// service make (Intel SDM 3A, 10.8.3.1). KVM works it out again whenever the
/// APIC is set, and may keep an older one until then.
fn priority(lapic: &[u8]) -> u32 {
    const TASK: usize = 0x80;
    const IN_SERVICE: usize = 0x100;
    let task = u32::from(lapic[TASK]);
    let serving = (0..256)
        .rev()
        .find(|vector| {
            lapic[IN_SERVICE + vector / 32 * 16 + vector % 32 / 8] & (1 << (vector % 8)) != 0
        })
        .map_or(0, |vector| {
            u32::try_from(vector).expect("a vector is small")
        });
    if task & 0xf0 >= serving & 0xf0 {
        task
    } else {
        serving & 0xf0
    }
}

/// The fields of `now` that are not what `then` had, each by its name. The
/// clocks are held to go on from where they were: by no more than what passes
/// between their being set and being read.
///
/// `since` is before the machine was put back: a clock that runs by itself may
/// have run on for as long as that is ago, and a hundredth more.
fn fields_other(then: &saved::State, now: &saved::State, since: Instant) -> Vec<String> {
    let ran = u64::try_from(since.elapsed().as_nanos() * 101 / 100).expect("a short while");
    let mut other = Vec::new();
    let mut held = |name: String, same: bool| {
        if !same {
            other.push(name);
        }
    };
    held(
        "the count of processors".into(),
        then.processors.len() == now.processors.len(),
    );
    held(
        "the count of devices".into(),
        then.devices.len() == now.devices.len(),
    );
    let mut whole = (then.clone(), now.clone());
    for (index, (then, now)) in then.processors.iter().zip(&now.processors).enumerate() {
        let name = |field: &str| format!("processor {index}: {field}");
        held(name("cpuid"), then.cpuid == now.cpuid);
        held(name("mp_state"), then.mp_state == now.mp_state);
        held(name("regs"), then.regs == now.regs);
        for (at, (then, now)) in segments(&then.sregs)
            .iter()
            .zip(&segments(&now.sregs))
            .enumerate()
        {
            held(
                name(&format!("sregs byte {at}: {then:#x} now {now:#x}")),
                then == now,
            );
        }
        held(name("xsave"), then.xsave == now.xsave);
        held(name("xcrs"), then.xcrs == now.xcrs);
        held(name("debug_regs"), then.debug_regs == now.debug_regs);
        held(name("events"), then.events == now.events);
        held(name("tsc_khz"), then.tsc_khz == now.tsc_khz);
        let apic = |lapic: &[u8]| {
            let mut lapic = lapic.to_vec();
            lapic[CURRENT_COUNT].fill(0);
            lapic[PRIORITY].fill(0);
            lapic
        };
        held(
            name(&format!(
                "lapic priority: {:x?} now {:x?}, made of {:#x}",
                &then.lapic[PRIORITY],
                &now.lapic[PRIORITY],
                priority(&now.lapic)
            )),
            now.lapic[PRIORITY] == then.lapic[PRIORITY]
                || now.lapic[PRIORITY] == priority(&now.lapic).to_le_bytes(),
        );
        for (register, (then, now)) in apic(&then.lapic)
            .chunks(16)
            .zip(apic(&now.lapic).chunks(16))
            .enumerate()
        {
            held(
                name(&format!(
                    "lapic {:#x}: {:x?} now {:x?}",
                    register * 16,
                    &then[..4],
                    &now[..4]
                )),
                then == now,
            );
        }
        held(name("the count of msrs"), then.msrs.len() == now.msrs.len());
        for (then, now) in then.msrs.iter().zip(&now.msrs) {
            let same = match then.index {
                TSC => {
                    now.data.wrapping_sub(then.data)
                        <= ran / 1_000 * u64::from(now_khz(&whole)) / 1_000
                }
                REFERENCE_COUNT => now.data.wrapping_sub(then.data) <= ran / 100,
                RUN_TIME => true,
                _ => then == now,
            };
            held(name(&format!("msr {:#x}", then.index)), same);
        }
    }
    for (then, now) in then.devices.iter().zip(&now.devices) {
        let name = |field: &str| format!("{}: {field}", then.name);
        let (Some(was), Some(is)) = (&then.transport, &now.transport) else {
            panic!("a device has a transport");
        };
        held(
            name("the count of queues"),
            was.queues.len() == is.queues.len(),
        );
        for (index, (then, now)) in was.queues.iter().zip(&is.queues).enumerate() {
            held(name(&format!("queue {index}")), then == now);
        }
        held(name("transport"), was == is);
        held(name("config"), then.config == now.config);
        held(name("msix"), then.msix == now.msix);
        held(name("next_port"), then.next_port == now.next_port);
        held(name("the rest"), then == now);
    }
    {
        let (then, now) = (&then.chips, &now.chips);
        let (Some(then), Some(now)) = (then, now) else {
            panic!("a state has its interrupt controllers");
        };
        held(
            "the count of interrupt controllers".into(),
            then.irqchips.len() == now.irqchips.len(),
        );
        for (index, (then, now)) in then.irqchips.iter().zip(&now.irqchips).enumerate() {
            held(format!("interrupt controller {index}"), then == now);
        }
        let clock = |bytes: &[u8]| u64::from_ne_bytes(bytes[..8].try_into().expect("8 bytes"));
        held(
            "the clock".into(),
            clock(&now.clock).wrapping_sub(clock(&then.clock)) <= ran,
        );
    }
    {
        let (Some(then), Some(now)) = (&then.legacy, &now.legacy) else {
            panic!("a state has its legacy devices");
        };
        held("serial port".into(), then.serial == now.serial);
        held("clock index".into(), then.clock_index == now.clock_index);
        held(
            "clock setting".into(),
            then.clock_setting == now.clock_setting,
        );
        // Of 3.58 MHz, 24 bits wide.
        let counted = now.timer.wrapping_sub(then.timer) & 0xff_ffff;
        held(
            format!("power-management timer, by {counted} in {ran} ns"),
            u64::from(counted) <= ran / 279,
        );
        held("pci address".into(), then.pci_address == now.pci_address);
    }
    // Whatever field a state comes to have that is not named above.
    for state in [&mut whole.0, &mut whole.1] {
        state.processors.clear();
        state.devices.clear();
        state.chips = None;
        state.legacy = None;
    }
    held("the rest of the state".into(), whole.0 == whole.1);
    other
}

fn now_khz(states: &(saved::State, saved::State)) -> u32 {
    states.1.processors[0].tsc_khz.max(1_000_000)
}

fn ping() -> bool {
    Command::new("ping")
        .args(["-c", "1", "-W", "2", "-q", "10.99.0.2"])
        .output()
        .expect("ping runs")
        .status
        .success()
}

/// The disk's bytes from `skip` (in 64 KiB) on, as the host has them.
fn on_the_host(disk: &std::path::Path, skip: usize) -> String {
    let output = Command::new("sh")
        .args([
            "-c",
            &format!(
                "dd if={} bs=64k skip={skip} count=4 2>/dev/null | sha256sum",
                disk.display()
            ),
        ])
        .output()
        .expect("sh runs");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .expect("a sum")
        .to_owned()
}

fn said(name: &str, mut values: Vec<u128>) {
    values.sort_unstable();
    println!(
        "virtax-try: {name}: median {} us, p99 {} us, least {}, most {} ({} of them)",
        values[values.len() / 2],
        values[(values.len() * 99).div_ceil(100).min(values.len()) - 1],
        values[0],
        values[values.len() - 1],
        values.len()
    );
}

/// The gate: a booted machine with a net and a vhost-user disk is put back
/// VIRTAX_TRY_ROUNDS (100) times in a row, each looked over whole.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine: needs root, KVM, the host module, VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_TAP (10.99.0.1/24)"]
async fn a_machine_put_back_in_place_is_what_it_was() {
    virtax_program::logs();
    let rounds = number("VIRTAX_TRY_ROUNDS", 100);
    let dirtied = number("VIRTAX_TRY_DIRTY_MIB", 16);
    let bed = Bed::make().await;
    let (vm, console, region) = bed.booted().await;
    let kept = console.answer(&vm, "kept", "sha256sum </tmp/kept").await;
    assert!(ping(), "the machine answers on its net");
    let _ = vm.pause();
    let point = tokio::task::block_in_place(|| point(&bed, &vm, &region));
    vm.resume().expect("the machine runs on");

    let compared = point
        .memory
        .iter()
        .map(|(_, then)| then.len() / PAGE)
        .sum::<usize>();
    let mut took: BTreeMap<String, Vec<u128>> = BTreeMap::new();
    let mut pages = Vec::new();
    let mut failed = 0;
    for round in 0..rounds {
        let dirty = console
            .answer(
                &vm,
                &format!("dirty{round}"),
                &format!("echo since >/tmp/mark; dd if=/dev/urandom of=/tmp/since bs=1M count={dirtied} 2>/dev/null; dd if=/dev/urandom of=/tmp/kept bs=1M count=4 conv=notrunc 2>/dev/null; cat /tmp/mark"),
            )
            .await;
        assert_eq!(dirty, "since");
        let started = Instant::now();
        let _ = vm.pause();
        // Every other time as the worker has it paused, its disks quiet too.
        if round % 2 == 1 {
            vm.quiet().expect("its disks have nothing under way");
        }
        let pausing = started.elapsed().as_micros();
        let rewound = vm
            .rewind(&point.state, &point.own, how())
            .expect("the machine is put back");
        let held = started.elapsed().as_micros();

        // Looked over while it is held, before anything of it runs.
        let other = tokio::task::block_in_place(|| pages_other(&vm, &point));
        let fields = fields_other(
            &point.state,
            &vm.save().expect("the state is taken"),
            started,
        );

        let resuming = Instant::now();
        vm.resume().expect("the machine runs on");
        let resuming = resuming.elapsed().as_micros();
        for (step, us) in rewound.steps.into_iter().chain([
            ("= pause".to_owned(), pausing),
            ("= resume".to_owned(), resuming),
            ("= whole".to_owned(), held + resuming),
        ]) {
            took.entry(step).or_default().push(us);
        }
        pages.push(u128::from(rewound.pages.dropped + rewound.pages.copied));

        // And from inside, by what it sees itself.
        let mark = console
            .answer(
                &vm,
                &format!("mark{round}"),
                "cat /tmp/mark; ls /tmp | wc -l",
            )
            .await;
        let sum = console
            .answer(&vm, &format!("sum{round}"), "sha256sum </tmp/kept")
            .await;
        let skip = 16 + (round * 7) % 1000;
        let read = console
            .answer(
                &vm,
                &format!("disk{round}"),
                &format!(
                    "dd if=/dev/vda bs=64k skip={skip} count=4 iflag=direct 2>/dev/null | sha256sum"
                ),
            )
            .await;
        let net = tokio::task::block_in_place(ping);
        let disk = read.starts_with(&on_the_host(&bed.disk, skip));
        let inside = mark == "then" && sum == kept;
        println!(
            "virtax-try: round {round}: {} pages undone, then all {compared} compared: {} differ; registers, clocks, queues: {} differ",
            pages.last().unwrap_or(&0),
            other.len(),
            fields.len(),
        );
        if !other.is_empty() || !fields.is_empty() || !inside || !disk || !net {
            failed += 1;
            println!(
                "virtax-try: round {round} FAILED: {} pages other {:x?}, fields {fields:?}, mark {mark:?}, kept {}, disk {disk}, net {net}",
                other.len(),
                &other[..other.len().min(8)],
                sum == kept,
            );
            assert!(failed < 5, "it fails over and over");
        }
    }
    for (step, values) in took {
        said(&step, values);
    }
    said("pages given up (not us)", pages);
    println!("virtax-try: {} of {rounds} restores clean", rounds - failed);
    assert_eq!(failed, 0);
    tokio::task::block_in_place(|| drop(vm));
    bed.control.remove(&region.name).unwrap().unwrap();
}

/// Each thing a rewind may leave undone is left undone on purpose, over and
/// over: what looks the machine over must find it every time.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine: needs root, KVM, the host module, VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_TAP (10.99.0.1/24)"]
async fn what_a_rewind_leaves_undone_is_always_found() {
    virtax_program::logs();
    let rounds = number("VIRTAX_TRY_ROUNDS", 10);
    let bed = Bed::make().await;
    let (vm, console, region) = bed.booted().await;
    let _ = vm.pause();
    let point = tokio::task::block_in_place(|| point(&bed, &vm, &region));
    vm.resume().expect("the machine runs on");
    // Every processor works at something as it is held, so that its registers
    // are not the idle loop's, the same at every hold.
    let work = "for i in 1 2 3 4; do (while :; do :; done) >/dev/null 2>&1 & done;";
    let mut found = BTreeMap::new();
    for round in 0..rounds {
        for undone in [Undone::Page, Undone::Register, Undone::Queue] {
            console
                .answer(
                    &vm,
                    &format!("dirty{round}{undone:?}"),
                    &format!("{work} dd if=/dev/urandom of=/tmp/since bs=1M count=2 2>/dev/null; dd if=/dev/vda of=/dev/null bs=64k count=4 iflag=direct 2>/dev/null"),
                )
                .await;
            let _ = vm.pause();
            let wrote = tokio::task::block_in_place(|| pages_other(&vm, &point));
            assert!(wrote.len() > 512, "it wrote 2 MiB at least");
            // As the worker asks for it, to ask the storage server in between.
            if round % 2 == 1 {
                vm.quiet().expect("its disks have nothing under way");
            }
            let page = wrote[(round * 7919 + 1) % wrote.len()];
            leave(undone, page);
            let started = Instant::now();
            vm.rewind(&point.state, &point.own, how())
                .expect("the machine is put back");
            assert!(planted(), "{undone:?} was left undone");
            leave(Undone::Nothing, 0);
            let pages = tokio::task::block_in_place(|| pages_other(&vm, &point));
            let fields = fields_other(
                &point.state,
                &vm.save().expect("the state is taken"),
                started,
            );
            let caught = match undone {
                Undone::Page => pages == [page] && fields.is_empty(),
                Undone::Register => {
                    pages.is_empty()
                        && !fields.is_empty()
                        && fields.iter().all(|field| field.ends_with(": regs"))
                }
                Undone::Queue => {
                    pages.is_empty() && fields.iter().any(|field| field.contains(": queue "))
                }
                Undone::Nothing | Undone::Translations => false,
            };
            match caught {
                true => println!(
                    "virtax-try: {undone:?} left undone on purpose. Found: pages {pages:x?}, state {fields:?}"
                ),
                false => println!(
                    "virtax-try: {undone:?} NOT FOUND: pages {pages:x?}, fields {fields:?}"
                ),
            }
            *found.entry(format!("{undone:?}")).or_insert(0) += usize::from(caught);
            // Put back whole before it runs on.
            let started = Instant::now();
            vm.rewind(&point.state, &point.own, how())
                .expect("the machine is put back");
            assert_eq!(
                tokio::task::block_in_place(|| pages_other(&vm, &point)),
                Vec::<u64>::new()
            );
            let fields = fields_other(
                &point.state,
                &vm.save().expect("the state is taken"),
                started,
            );
            assert_eq!(fields, Vec::<String>::new());
            vm.resume().expect("the machine runs on");
        }
    }
    for (undone, found) in &found {
        println!("virtax-try: left undone, {undone}: found {found} of {rounds}");
    }
    assert!(found.values().all(|found| *found == rounds));
    tokio::task::block_in_place(|| drop(vm));
    bed.control.remove(&region.name).unwrap().unwrap();
}

/// The layer a rewind undoes is named: with another's name nothing of the
/// machine is touched, and it runs on as it was. One whose rewind failed once
/// its memory was put back is no machine it ever was: it never runs on, and no
/// state of it is taken.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine: needs root, KVM, the host module, VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_TAP (10.99.0.1/24)"]
async fn a_machine_is_put_back_by_its_own_layer_and_whole_or_never_runs_on() {
    virtax_program::logs();
    let bed = Bed::make().await;
    let (vm, console, region) = bed.booted().await;
    let _ = vm.pause();
    let point = tokio::task::block_in_place(|| point(&bed, &vm, &region));
    vm.resume().expect("the machine runs on");
    console
        .answer(&vm, "since", "echo since >/tmp/since; cat /tmp/since")
        .await;

    let _ = vm.pause();
    let others = [layer("another.next")];
    for own in [&others[..], &[point.layer.clone()][..]] {
        let refused = vm.rewind(&point.state, own, how());
        assert!(
            matches!(refused, Err(NotRewound::Refused(_))),
            "{refused:?}"
        );
    }
    vm.resume().expect("the machine runs on");
    assert_eq!(
        console.answer(&vm, "still", "cat /tmp/since").await,
        "since"
    );

    let _ = vm.pause();
    let mut state = point.state.clone();
    // The last byte of CR4, of which every bit is reserved.
    state.processors[0].sregs[255] = 0xff;
    let torn = vm.rewind(&state, &point.own, how());
    assert!(matches!(torn, Err(NotRewound::Torn(_))), "{torn:?}");
    assert!(vm.resume().is_err());
    assert!(vm.save().is_err());
    let again = vm.rewind(&point.state, &point.own, how());
    assert!(matches!(again, Err(NotRewound::Refused(_))), "{again:?}");
    tokio::task::block_in_place(|| drop(vm));
}

/// A program that maps the same addresses anew all the time reads what its own
/// memory says is mapped after every rewind: no processor goes on with a
/// translation from after the point. Nothing in memory or in a processor's
/// state shows one, and it is seldom there to see: KVM forgets them all when a
/// processor runs on another of the host's than it last did, or its state is
/// put back from there. So all of this stays on one of the host's, and the
/// same rewinds are made with them left as they are, which the program must
/// find.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine: needs root, KVM, the host module, cc, VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_TAP (10.99.0.1/24)"]
async fn no_processor_reads_through_page_tables_of_the_time_given_up() {
    virtax_program::logs();
    let rounds = number("VIRTAX_TRY_ROUNDS", 1000);
    let cpus = number("VIRTAX_TRY_CPUS", 1);
    let pinned = Command::new("taskset")
        .args(["-a", "-c", "-p", "1", &std::process::id().to_string()])
        .stdout(std::process::Stdio::null())
        .status()
        .expect("taskset runs");
    assert!(pinned.success());
    let bed = Bed::of(cpus).await;
    let (vm, console, region) = bed.booted().await;
    let built = remaps();
    for (at, part) in built.chunks(256).enumerate() {
        let part: String = part.iter().map(|byte| format!("\\x{byte:02x}")).collect();
        console
            .answer(
                &vm,
                &format!("part{at}"),
                &format!("printf '{part}' >>/tmp/remaps && echo in"),
            )
            .await;
    }
    let up = console
        .answer(
            &vm,
            "remaps",
            &format!(
                "chmod +x /tmp/remaps; {{ /tmp/remaps & }} >/dev/null 2>&1; until [ $(ls /tmp/remapped-* | wc -l) = {cpus} ]; do sleep 0.1; done 2>/dev/null; echo up"
            ),
        )
        .await;
    assert_eq!(up, "up");
    // The shell that was asked is done, and the program runs alone.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = vm.pause();
    let point = tokio::task::block_in_place(|| point(&bed, &vm, &region));
    vm.resume().expect("the machine runs on");
    let said = || {
        let seen = console.0.lock().expect("the lock is not poisoned");
        seen.matches("virtax-try: stale").count()
    };
    let mut stale = BTreeMap::new();
    for undone in [Undone::Nothing, Undone::Translations] {
        leave(undone, 0);
        let before = said();
        for round in 0..rounds {
            // Some while of its own, so that either set is mapped as it is
            // held; and nothing else is asked of the machine, whose processor
            // would then have other page tables than at the point.
            tokio::time::sleep(Duration::from_micros(2_000 + (round as u64 * 977) % 5_000)).await;
            let _ = vm.pause();
            vm.rewind(&point.state, &point.own, Revert::Copy)
                .expect("the machine is put back");
            vm.resume().expect("the machine runs on");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        stale.insert(format!("{undone:?}"), said() - before);
    }
    leave(Undone::Nothing, 0);
    println!(
        "virtax-try: wrong reads in {rounds} rewinds each of {cpus} processors, by what was left undone: {stale:?}"
    );
    assert_eq!(stale["Nothing"], 0);
    // Machines of 2 and 4 processors had none left to see either way, on hosts
    // that are virtual machines themselves: theirs are said, not demanded.
    // AMD processors read as many as Intel ones with their translations left,
    // but for one early run on an EPYC 9V74 that read none: so on AMD they are
    // said, and only on Intel must there be some.
    let intel = std::fs::read_to_string("/proc/cpuinfo")
        .expect("the processors are told")
        .contains("GenuineIntel");
    assert!(
        !intel || cpus > 1 || stale["Translations"] > 0,
        "the program sees none left"
    );
    tokio::task::block_in_place(|| drop(vm));
    bed.control.remove(&region.name).unwrap().unwrap();
}

/// The program that maps the same addresses anew, for the machine to run.
fn remaps() -> Vec<u8> {
    let directory = tempfile::tempdir().expect("a directory");
    let built = directory.path().join("remaps");
    let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/rewind/remaps.c");
    let done = Command::new("cc")
        .args(["-O1", "-static", "-nostdlib", "-fno-stack-protector", "-s"])
        .args(["-Wl,--build-id=none", "-Wl,-z,noseparate-code"])
        .arg("-o")
        .args([built.as_os_str(), source.as_ref()])
        .status()
        .expect("cc runs");
    assert!(done.success());
    std::fs::read(built).expect("the program is there")
}

/// What stock virtax does to go back to a point: another machine is started
/// from it. Here in this very process, over memory of the module as the worker
/// makes it, with neither the vmm's program nor the worker's part counted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine: needs root, KVM, the host module, VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_TAP (10.99.0.1/24)"]
async fn what_starting_another_machine_from_the_point_takes() {
    let rounds = number("VIRTAX_TRY_ROUNDS", 30);
    let bed = Bed::make().await;
    let (vm, _console, region) = bed.booted().await;
    let _ = vm.pause();
    let point = tokio::task::block_in_place(|| point(&bed, &vm, &region));
    tokio::task::block_in_place(|| drop(vm));
    let (mut making, mut starting, mut whole, mut fresh) = (vec![], vec![], vec![], vec![]);
    for round in 0..rounds {
        let (_console, out) = Console::open();
        let started = Instant::now();
        let (over, memory) =
            bed.region(std::slice::from_ref(&point.layer), &format!("from-{round}"));
        making.push(started.elapsed().as_micros());
        let from = Instant::now();
        let vm = tokio::task::block_in_place(|| {
            bed.start(memory, out, Beginning::Carry(&point.state), round == 0)
        });
        starting.push(from.elapsed().as_micros());
        whole.push(started.elapsed().as_micros());
        if round == 0 {
            // What a fresh start from the point has other than the point.
            fresh = fields_other(
                &point.state,
                &vm.save().expect("the state is taken"),
                started,
            );
            println!(
                "virtax-try: a fresh start from the point: {} pages other, fields {fresh:?}",
                pages_other(&vm, &point).len()
            );
        }
        tokio::task::block_in_place(|| drop(vm));
        bed.control.remove(&over.name).unwrap().unwrap();
    }
    said("a region over the point", making);
    said("a machine from the state", starting);
    said("both", whole);
    drop(fresh);
    bed.control.remove(&region.name).unwrap().unwrap();
}

/// One of the machines that walk a tree of points.
struct Walker {
    bed: Bed,
    vm: Vm,
    console: Console,
    region: Region,
    /// The layers its memory stands on, and the one it writes to.
    under: Vec<MemoryLayerName>,
    own: MemoryLayerName,
}

/// A point of the tree, with the layers it stands on and what its machine
/// sees there.
struct Node {
    point: Point,
    under: Vec<MemoryLayerName>,
    mark: String,
    kept: String,
    of: usize,
}

/// Two machines, one started from a point of the other, go to random points of
/// the tree that both of them grow, their own and each other's, each looked
/// over whole; now and then something is left undone on purpose, which must be
/// found.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots two machines: needs root, KVM, the host module, VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT, VIRTAX_TRY_TAP (10.99.0.1/24) and VIRTAX_TRY_TAP_OTHER"]
async fn two_machines_go_to_any_point_of_their_tree() {
    virtax_program::logs();
    let rounds = number("VIRTAX_TRY_ROUNDS", 100);
    let most = number("VIRTAX_TRY_POINTS", 10);
    let mut random = number("VIRTAX_TRY_SEED", 7) as u64;
    let mut draw = |below: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        usize::try_from(random >> 8).expect("it fits") % below
    };
    let cpus = number("VIRTAX_TRY_CPUS", 2);
    let bed = Bed::of(cpus).await;
    let (vm, console, region) = bed.booted().await;
    let _ = vm.pause();
    let root = tokio::task::block_in_place(|| point(&bed, &vm, &region));
    let base = root.layer.clone();
    let other = Bed::at(cpus, wanted("VIRTAX_TRY_TAP_OTHER"), "10.99.0.3").await;
    let (second, memory) = other.region(std::slice::from_ref(&base), "other");
    let (told, out) = Console::open();
    let started = tokio::task::block_in_place(|| {
        other.start(memory, out, Beginning::Carry(&root.state), false)
    });
    vm.resume().expect("the machine runs on");
    let mut walkers = [
        Walker {
            bed,
            vm,
            console,
            under: vec![base.clone()],
            own: root.own[0].clone(),
            region,
        },
        Walker {
            bed: other,
            vm: started,
            console: told,
            under: vec![base.clone()],
            own: second.chain.own.clone(),
            region: second,
        },
    ];
    let kept = walkers[0]
        .console
        .answer(&walkers[0].vm, "kept", "sha256sum </tmp/kept")
        .await;
    let mut nodes = vec![Node {
        point: root,
        under: vec![base],
        mark: "then".into(),
        kept,
        of: 0,
    }];
    let (mut whole, mut of_another, mut found, mut planted_in) = (0, 0, 0, 0);
    let (mut held_us, mut pages) = (Vec::new(), Vec::new());
    for round in 0..rounds {
        let which = draw(2);
        let megabytes = [0, 1, 4, 16][draw(4)];
        let walker = &mut walkers[which];
        let mark = format!("round-{round}");
        let said = walker
            .console
            .answer(
                &walker.vm,
                &format!("dirty{round}"),
                &format!("echo {mark} >/tmp/mark; dd if=/dev/urandom of=/tmp/kept bs=1M seek={} count={megabytes} conv=notrunc 2>/dev/null; dd if=/dev/vda of=/dev/null bs=64k count=4 iflag=direct 2>/dev/null; cat /tmp/mark", draw(8)),
            )
            .await;
        assert_eq!(said, mark);
        if nodes.len() < most && draw(3) == 0 {
            let kept = walker
                .console
                .answer(&walker.vm, &format!("kept{round}"), "sha256sum </tmp/kept")
                .await;
            let _ = walker.vm.pause();
            walker.region.chain.own = walker.own.clone();
            let point =
                tokio::task::block_in_place(|| point(&walker.bed, &walker.vm, &walker.region));
            walker.vm.resume().expect("the machine runs on");
            walker.under.push(point.layer.clone());
            walker.own = point.own[0].clone();
            nodes.push(Node {
                point,
                under: walker.under.clone(),
                mark,
                kept,
                of: which,
            });
            continue;
        }
        let to = draw(nodes.len());
        let node = &nodes[to];
        let new = |walker: &Walker, last: &str| Onto {
            own: walker.own.clone(),
            over: node.under.clone(),
            new: layer(&format!("{}.{round}{last}", walker.region.name)),
        };
        let how = match round % 3 {
            0 => Revert::Drop,
            _ => Revert::Copy,
        };
        let _ = walker.vm.pause();
        if round % 2 == 1 {
            walker.vm.quiet().expect("its disks have nothing under way");
        }
        let looked = |walker: &Walker, since: Instant| {
            let other = tokio::task::block_in_place(|| pages_other(&walker.vm, &node.point));
            let state = walker.vm.save().expect("the state is taken");
            (other, fields_other(&node.point.state, &state, since))
        };
        // Left undone first: a page, a register, a queue, or the last layer
        // of the point.
        if draw(4) == 0 {
            let onto = new(walker, "p");
            let undone = [Undone::Page, Undone::Register, Undone::Queue][draw(3)];
            let differ = tokio::task::block_in_place(|| pages_other(&walker.vm, &node.point));
            let page = differ[draw(differ.len())];
            leave(undone, page);
            let since = Instant::now();
            walker
                .vm
                .rewind_onto(&node.point.state, std::slice::from_ref(&onto), how)
                .expect("the machine is put there");
            // One that is what it was at the point already cannot be left so.
            let was = planted();
            leave(Undone::Nothing, 0);
            walker.own = onto.new;
            let (other, fields) = looked(walker, since);
            planted_in += usize::from(was);
            let caught = match undone {
                Undone::Page => other == [page] && fields.is_empty(),
                _ => other.is_empty() && !fields.is_empty(),
            };
            found += usize::from(caught && was);
            println!(
                "virtax-try: round {round}: {undone:?} left undone on purpose, {was}, found {caught}: pages {other:x?}, state {fields:?}"
            );
        }
        let onto = new(walker, "");
        let since = Instant::now();
        let rewound = walker
            .vm
            .rewind_onto(&node.point.state, std::slice::from_ref(&onto), how)
            .expect("the machine is put there");
        held_us.push(since.elapsed().as_micros());
        pages.push(u128::from(rewound.pages.dropped + rewound.pages.copied));
        walker.own = onto.new;
        walker.under.clone_from(&node.under);
        let (other, fields) = looked(walker, since);
        walker.vm.resume().expect("the machine runs on");
        let mark = walker
            .console
            .answer(&walker.vm, &format!("mark{round}"), "cat /tmp/mark")
            .await;
        let sum = walker
            .console
            .answer(&walker.vm, &format!("sum{round}"), "sha256sum </tmp/kept")
            .await;
        let net = which == 1 || tokio::task::block_in_place(ping);
        let clean =
            other.is_empty() && fields.is_empty() && mark == node.mark && sum == node.kept && net;
        whole += usize::from(clean);
        of_another += usize::from(node.of != which);
        println!(
            "virtax-try: round {round}: machine {which} to point {to} of machine {}, {} layers, {} pages given up, all compared: {} differ; state: {} differ{}",
            node.of,
            node.under.len(),
            rewound.pages.dropped,
            other.len(),
            fields.len(),
            match clean {
                true => String::new(),
                false => format!(
                    " FAILED: {:x?} {fields:?} mark {mark:?} net {net}",
                    &other[..other.len().min(8)]
                ),
            }
        );
    }
    let switches = held_us.len();
    said("put on a point's layers, state and all", held_us);
    said("pages given up (not us)", pages);
    println!(
        "virtax-try: {whole} of {switches} switches whole, {of_another} of them to the other machine's points, over {} points; left undone on purpose: found {found} of {planted_in}",
        nodes.len()
    );
    assert_eq!((whole, found), (switches, planted_in));
    for walker in walkers {
        tokio::task::block_in_place(|| drop(walker.vm));
        walker
            .bed
            .control
            .remove(&walker.region.name)
            .unwrap()
            .unwrap();
    }
}
