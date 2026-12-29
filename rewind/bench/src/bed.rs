//! The machine that is measured, and what is done to it.

use anyhow::{Context as _, Result, bail};
use tokio_stream::StreamExt as _;
use virtax::{
    Arrival, Block, Bytes, Client, Device, Disk, Ended, Exec, MachineHandle, MachineId, Net,
    NetworkId, Phase, PointId, RemoveDisks, Size, Written,
};

pub const IMAGE: &str = "docker.io/library/busybox:1.37";

/// The machine's command: a process that counts in its own memory, a hundred
/// times a second.
pub const COUNTS: &str = "i=0; while :; do i=$((i+1)); echo $i >/run/count.new; mv /run/count.new /run/count; sleep 0.01; done";

pub struct Bed {
    pub client: Client,
    pub machine: MachineId,
    pub network: NetworkId,
}

/// Where the machine keeps what it writes under `/`.
#[derive(Clone, Copy, Debug)]
pub enum Root {
    /// In its memory.
    InMemory,
    /// On its boot disk, as when nothing else is asked for.
    OnDisk,
}

impl Root {
    /// On its disk, as virtax has it, unless `REWIND_BENCH_ROOT` is `memory`.
    pub fn asked() -> Result<Self> {
        match std::env::var("REWIND_BENCH_ROOT").as_deref() {
            Err(_) | Ok("disk") => Ok(Self::OnDisk),
            Ok("memory") => Ok(Self::InMemory),
            Ok(other) => bail!("REWIND_BENCH_ROOT is {other}, neither disk nor memory"),
        }
    }

    pub fn said(self) -> &'static str {
        match self {
            Self::InMemory => "memory",
            Self::OnDisk => "disk",
        }
    }
}

impl Bed {
    /// A machine of `image` that runs `line`, up once `up` ends well in it.
    pub async fn make(image: &str, line: &str, up: &str) -> Result<Self> {
        Self::with(image, line, up, Root::asked()?, size()?).await
    }

    pub async fn with(image: &str, line: &str, up: &str, root: Root, size: Size) -> Result<Self> {
        let client = Client::from_env().await?;
        let network = client.networks().create().name("rewind-bench").await?;
        let disk = client.disks().from_image(image).wait().await?;
        let made = client
            .machines()
            .create_oci(&disk.id, size)
            .name("rewind-bench")
            .net(Net::new("main", &network.id))
            .env("VIRTAX_ROOT", root.said())
            .command(["sh", "-c", line])
            .wait()
            .await?;
        let machine = arrived(made)?;
        let bed = Self {
            client,
            machine,
            network: network.id,
        };
        ran(&bed.client.machine(&bed.machine), up).await?;
        Ok(bed)
    }

    /// Another machine of this image on the same network, running `line`.
    pub async fn beside(&self, name: &str, line: &str, size: Size) -> Result<MachineHandle> {
        let disk = self.client.disks().from_image(IMAGE).wait().await?;
        let made = self
            .client
            .machines()
            .create_oci(&disk.id, size)
            .name(name)
            .net(Net::new("main", &self.network))
            .env("VIRTAX_ROOT", Root::asked()?.said())
            .command(["sh", "-c", line])
            .wait()
            .await?;
        Ok(self.client.machine(&arrived(made)?))
    }

    /// The machine's address on its network.
    pub async fn address(&self) -> Result<String> {
        let machine = self.client.machine(&self.machine).get().await?;
        let nets = machine
            .shape
            .devices
            .iter()
            .filter_map(|device| match device {
                Device::Net(net) => net.address.clone(),
                _ => None,
            });
        nets.into_iter()
            .next()
            .context("the machine has no address")
    }

    /// A machine made from the point, with a disk of its own.
    pub async fn fresh(&self, point: &PointId) -> Result<MachineHandle> {
        self.fresh_with(point, None).await
    }

    /// The same, with a second disk where the point has one.
    pub async fn fresh_with(&self, point: &PointId, data: Option<Block>) -> Result<MachineHandle> {
        let copy: Disk = self.client.point(point).boot_disk().await?;
        let mut made = self
            .client
            .machines()
            .create_from_point(point, &copy.id)
            .name("rewind-bench-fresh")
            .net(Net::new("main", &self.network));
        if let Some(data) = data {
            made = made.block(data);
        }
        let made = made.wait().await?;
        Ok(self.client.machine(&arrived(made)?))
    }

    pub async fn remove(self) -> Result<()> {
        gone(&self.client.machine(&self.machine)).await?;
        self.client.network(&self.network).remove().await?;
        Ok(())
    }
}

pub fn size() -> Result<Size> {
    let gib = match std::env::var("REWIND_BENCH_GIB") {
        Ok(gib) => gib.parse().context("REWIND_BENCH_GIB is no number")?,
        Err(_) => 1,
    };
    Ok(Size::new(2, Bytes::gib(gib)))
}

/// The size of a machine that only stands beside the measured one.
pub fn small() -> Size {
    Size::new(1, Bytes::mib(512))
}

/// Removes a machine and its disk.
pub async fn gone(machine: &MachineHandle) -> Result<()> {
    if machine.get().await?.phase != Phase::Stopped {
        machine.stop().force().wait().await?;
    }
    machine.remove().disks(RemoveDisks::All).await?;
    Ok(())
}

fn arrived(arrival: Arrival) -> Result<MachineId> {
    match arrival {
        Arrival::Arrived(machine) => Ok(machine.id.clone()),
        other => bail!("the machine does not run: {other:?}"),
    }
}

/// What a shell in the machine writes for `line`, which must end well.
pub async fn ran(machine: &MachineHandle, line: &str) -> Result<String> {
    let mut written = machine
        .exec(Exec::new(["sh", "-c", line]), tokio_stream::empty())
        .await
        .with_context(|| format!("cannot run {line}"))?;
    let (mut output, mut errors) = (Vec::new(), Vec::new());
    while let Some(next) = written.next().await {
        match next? {
            Written::Output(bytes) => output.extend(bytes),
            Written::Errors(bytes) => errors.extend(bytes),
            Written::Exited(ended) => {
                if ended != Ended::Code(0) {
                    bail!("{line}: {ended:?}: {}", String::from_utf8_lossy(&errors));
                }
                return Ok(String::from_utf8(output)?);
            }
            _ => {}
        }
    }
    bail!("{line}: its end was never said")
}

/// Waits until `line` ends well in the machine.
pub async fn until(machine: &MachineHandle, line: &str) -> Result<()> {
    let from = std::time::Instant::now();
    while let Err(error) = ran(machine, line).await {
        if from.elapsed() > std::time::Duration::from_secs(10) {
            return Err(error).with_context(|| format!("never so: {line}"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Ok(())
}

/// The process on this host that holds the machine's tap, which is its vmm:
/// known when the harness runs as root on the machine's own worker.
pub fn process(machine: &MachineId) -> Option<u32> {
    let held = std::fs::read("/var/lib/virtax/worker/held.json").ok()?;
    let held: serde_json::Value = serde_json::from_slice(&held).ok()?;
    let tap = held
        .get(machine.to_string())?
        .get("taps")?
        .get(0)?
        .as_str()?
        .to_owned();
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let process = entry.file_name().to_str()?.parse().ok()?;
            let open = std::fs::read_dir(entry.path().join("fdinfo")).ok()?;
            open.flatten()
                .filter_map(|open| std::fs::read_to_string(open.path()).ok())
                .any(|open| of_tap(&open, &tap))
                .then_some(process)
        })
}

/// Whether what the kernel says of an open file is of the tap named `tap`.
fn of_tap(open: &str, tap: &str) -> bool {
    open.lines()
        .filter_map(|line| line.strip_prefix("iff:"))
        .any(|name| name.trim() == tap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tap_is_known_by_its_whole_name() {
        let open = "pos:\t0\nflags:\t02104002\nmnt_id:\t26\niff:\tvirtax-x04cb123\n";
        assert!(of_tap(open, "virtax-x04cb123"));
        assert!(!of_tap(open, "virtax-x04cb12"));
        assert!(!of_tap("pos:\t0\n", "virtax-x04cb123"));
    }
}
