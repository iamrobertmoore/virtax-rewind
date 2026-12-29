//! A rewind cut short: the worker, the storage server or the machine's own
//! vmm is killed at a moment drawn at random while a rewind goes on. What
//! runs after is all of the point or all of what the machine was, its memory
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
}

impl Killed {
    const ALL: [Self; 4] = [
        Self::Worker,
        Self::Storage,
        Self::Vmm,
        Self::WorkerAndStorage,
    ];

    fn said(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Storage => "storage server",
            Self::Vmm => "vmm",
            Self::WorkerAndStorage => "worker and storage server",
        }
    }

    fn processes(self, machine: &MachineHandle) -> Result<Vec<String>> {
        let services: &[_] = match self {
            Self::Vmm => {
                let vmm = bed::process(machine.id()).context("the machine's vmm is not found")?;
                return Ok(vec![vmm.to_string()]);
            }
            Self::Worker => &["virtax-worker"],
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
        services.iter().map(main).collect()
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

pub async fn kills(rounds: usize) -> Result<serde_json::Value> {
    let up = "until [ -s /run/count ]; do sleep 0.01; done";
    let bed = Bed::with(bed::IMAGE, bed::COUNTS, up, bed::Root::OnDisk, bed::size()?).await?;
    let machine = bed.client.machine(&bed.machine);
    let data = bed.client.disks().from_image(bed::IMAGE).wait().await?;
    machine.plug(Block::new("data", &data.id)).await?;
    bed::until(&machine, "grep -qx data /sys/block/vd*/serial").await?;

    let mut then = 1;
    let mut point = pointed(&machine, then).await?;
    // How long one takes that is left alone: what the moments are drawn from.
    let mut alone = Times::new();
    for number in 2..12 {
        ran(&machine, &stamp(number)).await?;
        let begun = Instant::now();
        machine.rewind().await?;
        alone.took(begun.elapsed());
    }
    let span = alone.median() * 5 / 4;
    let mut random = 0x9e37_79b9_7f4a_7c15u64;
    let mut came: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    let (mut whole, mut failed) = (0, Vec::new());
    for round in 0..rounds {
        let killed = Killed::ALL[round % Killed::ALL.len()];
        let number = 100 + round;
        ran(&machine, &stamp(number)).await?;
        let before = found(&machine).await?;
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let after = span.mul_f64((random % 10_000) as f64 / 10_000.0);
        let processes = killed.processes(&machine)?;
        let kill = async {
            tokio::time::sleep(after).await;
            std::process::Command::new("kill")
                .arg("-9")
                .args(&processes)
                .status()
        };
        let (answer, status) = tokio::join!(async { machine.rewind().await }, kill);
        status?;
        let (then_said, since_said) = (format!("{then:07}"), format!("{number:07}"));
        let now = answers(&machine).await?;
        let came_to = outcome(&before, &now, &then_said, &since_said);
        eprintln!(
            "{round}: {} killed after {:.1} ms, {}: {}",
            killed.said(),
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
                *came
                    .entry(killed.said())
                    .or_default()
                    .entry(came_to)
                    .or_default() += 1;
            }
            Err(error) => failed.push(format!("round {round}, {}: {error:#}", killed.said())),
        }
        // systemd waits longer before each start of a service that was killed
        // often: every round begins as the first did.
        std::process::Command::new("systemctl")
            .args(["reset-failed", "virtax-worker", "virtax-storage"])
            .status()?;
        // A worker that started since, or a machine that did, has no latest
        // point to go back to.
        let from = std::mem::replace(&mut point, pointed(&machine, 1_000_000 + round).await?);
        then = 1_000_000 + round;
        bed.client.point(&from).remove().await?;
    }
    bed.client.point(&point).remove().await?;
    bed.remove().await?;
    Ok(serde_json::json!({
        "root": bed::Root::OnDisk.said(),
        "rounds": rounds,
        "whole": whole,
        "failed": failed,
        "disk_mib": DISK_MIB,
        "memory_mib": MEMORY_MIB,
        "alone_ms": alone.said(),
        "came_to": came,
    }))
}
