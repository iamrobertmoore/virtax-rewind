//! A rewind cut short: the worker, the storage server or the machine's own
//! vmm, or two of them, are killed at a moment drawn at random while a rewind
//! to the latest point goes on, or a switch to an earlier one. What runs after is all of the point or all of what the machine was, its memory
//! and its disk together, and never some of each. Run as root on the
//! machine's own worker.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use virtax::{Block, MachineHandle, Phase, PointId};

use crate::bed::{self, Bed, ran};
use crate::count::Times;

/// What of the disk and of the memory every round writes over.
const DISK_MIB: usize = 48;
const MEMORY_MIB: usize = 16;

const DEVICE: &str = "d=/dev/$(grep -lx data /sys/block/vd*/serial | cut -d/ -f4)";

#[derive(Clone, Copy, Debug)]
enum Killed {
    Worker,
    Storage,
    Vmm,
    WorkerAndStorage,
    WorkerAndVmm,
}

impl Killed {
    const ALL: [Self; 5] = [
        Self::Worker,
        Self::Storage,
        Self::Vmm,
        Self::WorkerAndStorage,
        Self::WorkerAndVmm,
    ];

    fn said(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Storage => "storage server",
            Self::Vmm => "vmm",
            Self::WorkerAndStorage => "worker and storage server",
            Self::WorkerAndVmm => "worker and vmm",
        }
    }

    fn processes(self, machine: &MachineHandle) -> Result<Vec<String>> {
        let vmm = match self {
            Self::Vmm | Self::WorkerAndVmm => {
                Some(bed::process(machine.id()).context("the machine's vmm is not found")?)
            }
            _ => None,
        };
        let services: &[_] = match self {
            Self::Vmm => &[],
            Self::Worker | Self::WorkerAndVmm => &["virtax-worker"],
            Self::Storage => &["virtax-storage"],
            Self::WorkerAndStorage => &["virtax-worker", "virtax-storage"],
        };
        let main = |service: &&str| -> Result<String> {
            let said = std::process::Command::new("systemctl")
                .args(["show", "--value", "-p", "MainPID", service])
                .output()?;
            let process = String::from_utf8(said.stdout)?.trim().to_owned();
            ensure!(
                !process.is_empty() && process != "0",
                "{service} does not run"
            );
            Ok(process)
        };
        let vmm = vmm.into_iter().map(|vmm| Ok(vmm.to_string()));
        services.iter().map(main).chain(vmm).collect()
    }
}

/// The disk and a file in memory, each written full of one number.
fn stamp(number: usize) -> String {
    format!(
        "{DEVICE}; full() {{ yes $(printf %07d {number}) | dd of=$1 bs=1M count=$2 iflag=fullblock $3 2>/dev/null; }}; \
         full $d {DISK_MIB} oflag=direct && full /run/stamped {MEMORY_MIB} && sync"
    )
}

/// Each number found in them, which is one when all of it is of one time.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    boot: String,
    memory: String,
    disk: String,
}

async fn found(machine: &MachineHandle) -> Result<Found> {
    let line = format!(
        "{DEVICE}; cat /proc/sys/kernel/random/boot_id; uniq /run/stamped 2>/dev/null | sort -u | xargs; \
         dd if=$d bs=1M count={DISK_MIB} iflag=direct 2>/dev/null | uniq | sort -u | xargs"
    );
    let said = ran(machine, &line).await?;
    let lines: Vec<_> = said.split('\n').map(str::to_owned).collect();
    let [boot, memory, disk, ..] = &lines[..] else {
        bail!("it says {said:?}");
    };
    Ok(Found {
        boot: boot.clone(),
        memory: memory.clone(),
        disk: disk.clone(),
    })
}

/// What it holds once it answers again.
async fn answers(machine: &MachineHandle) -> Result<Found> {
    let from = Instant::now();
    loop {
        let error = match tokio::time::timeout(Duration::from_secs(20), found(machine)).await {
            Ok(Ok(found)) => return Ok(found),
            Ok(Err(error)) => error,
            Err(_) => anyhow::anyhow!("no answer in 20 s"),
        };
        if from.elapsed() > Duration::from_secs(120) {
            return Err(error.context("it never answers again"));
        }
        if let Ok(now) = machine.get().await
            && now.phase == Phase::Stopped
        {
            let _ = machine.start().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// What a round came to.
fn outcome(before: &Found, after: &Found, then: &str, since: &str) -> Result<&'static str> {
    let same_run = before.boot == after.boot;
    match (same_run, after.memory.as_str(), after.disk.as_str()) {
        (true, memory, disk) if memory == then && disk == then => Ok("put back"),
        (true, memory, disk) if memory == since && disk == since => Ok("ran on as it was"),
        (false, _, disk) if disk == then => Ok("started again from the point's disk"),
        (false, _, disk) if disk == since => Ok("started again from its disk as it was"),
        _ => bail!("some of each: {after:?}"),
    }
}

async fn pointed(machine: &MachineHandle, number: usize) -> Result<PointId> {
    ran(machine, &stamp(number)).await?;
    // Linux makes its boot id up as it is first read: one not read by the
    // point is another after each rewind.
    found(machine).await?;
    Ok(machine.capture().name("rewind-bench").wait().await?.id)
}

/// The two latest points of a machine, and the number each was full of.
struct Pair {
    earlier: (PointId, usize),
    latest: (PointId, usize),
}

impl Pair {
    /// With `number` and the one after it.
    async fn taken(machine: &MachineHandle, number: usize) -> Result<Self> {
        Ok(Self {
            earlier: (pointed(machine, number).await?, number),
            latest: (pointed(machine, number + 1).await?, number + 1),
        })
    }

    /// To the earlier one the machine is put on other layers.
    async fn goes(&self, machine: &MachineHandle, to_earlier: bool) -> Result<()> {
        match to_earlier {
            true => machine.rewind().to(self.earlier.0.clone()).await?,
            false => machine.rewind().await?,
        };
        Ok(())
    }

    fn said(&self, earlier: bool) -> String {
        let of = if earlier { &self.earlier } else { &self.latest };
        format!("{:07}", of.1)
    }

    async fn gone(self, bed: &Bed) -> Result<()> {
        for (point, _) in [self.latest, self.earlier] {
            bed.client.point(&point).remove().await?;
        }
        Ok(())
    }
}

/// Each point leaves what was written before it in the machine's disks for
/// good: a new machine takes its place before the pool is full of them.
const ROUNDS_OF_A_MACHINE: usize = 30;

async fn made() -> Result<(Bed, MachineHandle)> {
    let up = "until [ -s /run/count ]; do sleep 0.01; done";
    let bed = Bed::with(bed::IMAGE, bed::COUNTS, up, bed::Root::OnDisk, bed::size()?).await?;
    let machine = bed.client.machine(&bed.machine);
    let data = bed.client.disks().from_image(bed::IMAGE).wait().await?;
    machine.plug(Block::new("data", &data.id)).await?;
    bed::until(&machine, "grep -qx data /sys/block/vd*/serial").await?;
    Ok((bed, machine))
}

pub async fn kills(rounds: usize) -> Result<serde_json::Value> {
    let (mut bed, mut machine) = made().await?;
    // How long each takes that is left alone: what the moments are drawn from.
    let mut points = Pair::taken(&machine, 1).await?;
    let mut alone = [Times::new(), Times::new()];
    for number in 3..23 {
        ran(&machine, &stamp(number)).await?;
        let to_earlier = number % 2 == 0;
        let begun = Instant::now();
        points.goes(&machine, to_earlier).await?;
        alone[usize::from(to_earlier)].took(begun.elapsed());
        if to_earlier {
            // The one it stands on is its latest again.
            let from = std::mem::replace(&mut points, Pair::taken(&machine, 1).await?);
            from.gone(&bed).await?;
        }
    }
    let mut random = 0x9e37_79b9_7f4a_7c15u64;
    let mut came: BTreeMap<String, BTreeMap<&str, usize>> = BTreeMap::new();
    let (mut whole, mut failed) = (0, Vec::new());
    for round in 0..rounds {
        if round > 0 && round % ROUNDS_OF_A_MACHINE == 0 {
            points.gone(&bed).await?;
            bed.remove().await?;
            (bed, machine) = made().await?;
            points = Pair::taken(&machine, 1).await?;
        }
        let killed = Killed::ALL[round % Killed::ALL.len()];
        let to_earlier = round / Killed::ALL.len() % 2 == 1;
        let kind = match to_earlier {
            true => format!("{} in a switch", killed.said()),
            false => killed.said().to_owned(),
        };
        let number = 100 + round;
        ran(&machine, &stamp(number)).await?;
        let before = found(&machine).await?;
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let span = alone[usize::from(to_earlier)].median() * 5 / 4;
        let after = span.mul_f64((random % 10_000) as f64 / 10_000.0);
        let processes = killed.processes(&machine)?;
        let kill = async {
            tokio::time::sleep(after).await;
            std::process::Command::new("kill")
                .arg("-9")
                .args(&processes)
                .status()
        };
        let (answer, status) = tokio::join!(points.goes(&machine, to_earlier), kill);
        status?;
        let (then_said, since_said) = (points.said(to_earlier), format!("{number:07}"));
        let now = answers(&machine).await?;
        let came_to = outcome(&before, &now, &then_said, &since_said);
        eprintln!(
            "{round}: {kind} killed after {:.1} ms, {}: {}",
            after.as_secs_f64() * 1e3,
            match &answer {
                Ok(_) => "answered".to_owned(),
                Err(error) => format!("{error:#}"),
            },
            match &came_to {
                Ok(came_to) => (*came_to).to_owned(),
                Err(error) => format!("{error:#}"),
            }
        );
        match came_to {
            Ok(came_to) => {
                whole += 1;
                *came.entry(kind).or_default().entry(came_to).or_default() += 1;
            }
            Err(error) => failed.push(format!("round {round}, {kind}: {error:#}")),
        }
        // systemd waits longer before each start of a service that was killed
        // often: every round begins as the first did.
        std::process::Command::new("systemctl")
            .args(["reset-failed", "virtax-worker", "virtax-storage"])
            .status()?;
        // A worker that started since, or a machine that did, has no latest
        // point to go back to.
        let next = Pair::taken(&machine, 1_000_000 + 2 * round).await?;
        std::mem::replace(&mut points, next).gone(&bed).await?;
    }
    points.gone(&bed).await?;
    bed.remove().await?;
    Ok(serde_json::json!({
        "root": bed::Root::OnDisk.said(),
        "rounds": rounds,
        "whole": whole,
        "failed": failed,
        "disk_mib": DISK_MIB,
        "memory_mib": MEMORY_MIB,
        "alone_ms": { "rewind": alone[0].said(), "switch": alone[1].said() },
        "came_to": came,
    }))
}
