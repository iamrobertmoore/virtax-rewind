//! Every reason a machine is not put back, brought about on purpose: each
//! time the call must be refused with that reason, the machine must run on
//! with what it had, and a new point must make it one to be put back again.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use virtax::{Block, Bytes, Conflict, Error, MachineHandle, Most, PointId, Size};

use crate::bed::{Bed, Root, ran};

const MARK: &str = "/run/of-a-refusal";

pub async fn refusals() -> Result<serde_json::Value> {
    let mut said = Vec::new();
    // With room for one more processor and more memory.
    let most = Most::new().cpus(3).memory(Bytes::gib(2));
    let size = Size::new(2, Bytes::gib(1)).most(most);
    for case in [
        Case::NoPoint,
        Case::AnOlderPoint,
        Case::ItsBootDiskWritten,
        Case::AnotherDiskWritten,
        Case::ANetSince,
        Case::ProcessorsSince,
        Case::MemorySince,
        Case::Stopped,
    ] {
        let root = match case {
            Case::ItsBootDiskWritten => Root::OnDisk,
            _ => Root::InMemory,
        };
        let up = "until [ -s /run/count ]; do sleep 0.01; done";
        let bed = Bed::with(crate::bed::IMAGE, crate::bed::COUNTS, up, root, size).await?;
        let why = case.brought_about(&bed).await;
        let gone = bed.remove().await;
        let why = why.with_context(|| format!("{case:?}"))?;
        gone?;
        eprintln!("{case:?}: {why}");
        said.push(serde_json::json!({ "case": format!("{case:?}"), "why": why }));
    }
    Ok(serde_json::json!({ "refused": said.len(), "of": said.len(), "cases": said }))
}

#[derive(Clone, Copy, Debug)]
enum Case {
    NoPoint,
    AnOlderPoint,
    ItsBootDiskWritten,
    AnotherDiskWritten,
    ANetSince,
    ProcessorsSince,
    MemorySince,
    Stopped,
}

impl Case {
    /// Whether to try again with a new point: a file system on a disk writes
    /// some of it on its own a while after it is mounted or written to, and
    /// such a machine goes back once that is done.
    fn settles(self, why: &str, from: Instant) -> bool {
        matches!(self, Self::ItsBootDiskWritten | Self::AnotherDiskWritten)
            && why.contains("was written since")
            && from.elapsed() < Duration::from_secs(30)
    }

    /// Brings it about, and answers what the refusal said.
    async fn brought_about(self, bed: &Bed) -> Result<String> {
        let machine = bed.client.machine(&bed.machine);
        let point = async || -> Result<PointId> {
            Ok(machine.capture().name("rewind-bench").wait().await?.id)
        };
        let mut points = Vec::new();
        let mut to = None;
        let says = match self {
            Self::NoPoint => "no point was taken",
            Self::AnOlderPoint => {
                points.push(point().await?);
                points.push(point().await?);
                to = points.first().cloned();
                "its latest point is"
            }
            Self::ItsBootDiskWritten => {
                points.push(point().await?);
                ran(&machine, "echo x >/root/written; sync").await?;
                "was written since"
            }
            Self::AnotherDiskWritten => {
                let disk = bed.client.disks().from_image(crate::bed::IMAGE);
                let disk = disk.wait().await?;
                let block = Block::new("data", &disk.id).mount_at("/data");
                machine.plug(block).await?;
                until(&machine, "grep -q ' /data ' /proc/mounts").await?;
                let from = Instant::now();
                loop {
                    points.push(point().await?);
                    match machine.rewind().await {
                        Ok(_) => break,
                        Err(Error::Conflict(Conflict::CannotRewind { why, .. }))
                            if self.settles(&why, from) =>
                        {
                            ran(&machine, "sync; sleep 1").await?;
                        }
                        Err(other) => return Err(other).context("with a disk not written"),
                    }
                }
                ran(&machine, "echo x >/data/written; sync").await?;
                "was written since"
            }
            Self::ANetSince => {
                points.push(point().await?);
                machine.add_net(&bed.network).await?;
                until(&machine, "[ $(ls -d /sys/class/net/eth* | wc -l) = 2 ]").await?;
                "devices then and has"
            }
            Self::ProcessorsSince => {
                points.push(point().await?);
                machine.add_cpus(1).await?;
                until(&machine, "[ $(grep -c ^processor /proc/cpuinfo) = 3 ]").await?;
                "no longer built as it was then"
            }
            Self::MemorySince => {
                points.push(point().await?);
                let had = ran(&machine, "awk '/MemTotal/{print $2}' /proc/meminfo").await?;
                machine.add_memory(Bytes::mib(128)).await?;
                let more = format!(
                    "[ $(awk '/MemTotal/{{print $2}}' /proc/meminfo) -gt {} ]",
                    had.trim()
                );
                until(&machine, &more).await?;
                "memory was resized since"
            }
            Self::Stopped => {
                points.push(point().await?);
                machine.stop().force().wait().await?;
                let refused = machine.rewind().await;
                clear(bed, points).await?;
                // The API itself refuses this one, before any worker is asked.
                return match refused {
                    Err(Error::Conflict(Conflict::WrongPhase { phase, .. })) => {
                        Ok(format!("the machine is in the phase {phase:?}"))
                    }
                    Err(other) => bail!("refused another way: {other:?}"),
                    Ok(_) => bail!("it was put back"),
                };
            }
        };
        ran(&machine, &format!("echo x >{MARK}")).await?;
        let vmm = crate::bed::process(&bed.machine);
        let count = counted(&machine).await?;
        let why = refused(&machine, to).await?;
        ensure!(
            why.contains(says),
            "it is refused for another reason: {why}"
        );
        ran(&machine, &format!("test -s {MARK}"))
            .await
            .context("the refused machine lost what it had")?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        ensure!(counted(&machine).await? > count, "its process stands still");
        let from = Instant::now();
        loop {
            points.push(point().await?);
            ran(&machine, &format!("rm {MARK}")).await?;
            match machine.rewind().await {
                Ok(_) => break,
                Err(Error::Conflict(Conflict::CannotRewind { why, .. }))
                    if self.settles(&why, from) =>
                {
                    ran(&machine, &format!("echo x >{MARK}; sync; sleep 1")).await?;
                }
                Err(other) => return Err(other).context("after a new point"),
            }
        }
        ran(&machine, &format!("test -s {MARK}"))
            .await
            .context("it is not as at the new point")?;
        ensure!(
            vmm == crate::bed::process(&bed.machine),
            "the machine changed its process"
        );
        clear(bed, points).await?;
        Ok(why)
    }
}

async fn clear(bed: &Bed, points: Vec<PointId>) -> Result<()> {
    for point in points {
        bed.client.point(&point).remove().await?;
    }
    Ok(())
}

async fn counted(machine: &MachineHandle) -> Result<u64> {
    Ok(ran(machine, "cat /run/count").await?.trim().parse()?)
}

/// Asks for a rewind that must be refused, and answers why it was.
async fn refused(machine: &MachineHandle, to: Option<PointId>) -> Result<String> {
    let mut rewind = machine.rewind();
    if let Some(to) = to {
        rewind = rewind.to(to);
    }
    match rewind.await {
        Err(Error::Conflict(Conflict::CannotRewind { why, .. })) => Ok(why),
        Err(other) => bail!("refused another way: {other:?}"),
        Ok(_) => bail!("it was put back"),
    }
}

async fn until(machine: &MachineHandle, line: &str) -> Result<()> {
    let from = Instant::now();
    while ran(machine, line).await.is_err() {
        ensure!(from.elapsed() < Duration::from_secs(10), "never so: {line}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}
