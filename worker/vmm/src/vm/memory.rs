use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;

use anyhow::Context;
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;
use vhost::VhostUserMemoryRegionInfo;
use virtax_host_module::{
    Memory, MemoryLayerName, MemoryName, RebaseFailure, Revert, RevertFailure, Reverted,
};
use vm_memory::mmap::MmapRegion;
use vm_memory::{
    FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion,
    GuestRegionMmap,
};

use super::arch::{self, Stretch};
use super::virtio::mem::{BLOCK, Region};
use crate::assets::Mapping;

#[derive(Debug, Clone)]
pub enum Backing {
    Plain,
    Module(MemoryName),
    File(Arc<File>),
}

impl Backing {
    pub fn keeps_contents(&self) -> bool {
        match self {
            Self::Plain => false,
            Self::Module(_) | Self::File(_) => true,
        }
    }
}

pub fn plain(size: u64) -> anyhow::Result<File> {
    // SAFETY: the name is a valid C string and memfd_create takes no other pointer.
    let fd = unsafe { libc::memfd_create(c"virtax-memory".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("cannot make the machine's memory");
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(size)
        .context("cannot size the machine's memory")?;
    Ok(file)
}

const PAGE: u64 = 4096;

/// Where the memory of a region is put: on the layers `over`, from the lowest
/// up, with an empty own layer named `new` in place of `own`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Onto {
    pub own: MemoryLayerName,
    pub over: Vec<MemoryLayerName>,
    pub new: MemoryLayerName,
}

/// Why what a machine wrote was not undone.
#[derive(Debug, thiserror::Error)]
pub enum NotUndone {
    /// None of it was: its memory is as it left it.
    #[error("{0:#}")]
    Unchanged(anyhow::Error),
    /// Some of it may have been.
    #[error("{0:#}")]
    InPart(anyhow::Error),
}

pub enum Giver {
    Punch(Arc<File>),
    Release(Arc<Memory>),
}

impl Giver {
    /// Seals the memory taken from the host module, so that nothing more is
    /// laid into it while the machine runs: returns once no write into it is
    /// in flight. Sealing again changes nothing; a memory not of the module
    /// has nothing to seal.
    pub fn seal(&self) -> anyhow::Result<()> {
        if let Self::Release(memory) = self {
            memory
                .seal()
                .context("the machine's memory cannot be sealed before it runs")?;
        }
        Ok(())
    }

    /// Whether the memory can be put back to what it held when its layer
    /// below was last frozen.
    pub fn rewinds(&self) -> anyhow::Result<()> {
        match self {
            Self::Release(_) => Ok(()),
            Self::Punch(_) => anyhow::bail!("its memory is not of the host module"),
        }
    }

    /// Undoes every page the machine wrote since the layer below its own was
    /// frozen, so that its memory is what it was then: how many pages were
    /// given up and how many copied over. `own` names the layer that is on
    /// top of each region since that freeze; the host module undoes nothing in
    /// another. One from before it had a call for this gives all pages up,
    /// looking at every one there is.
    pub fn rewind(&self, own: &[MemoryLayerName], revert: Revert) -> Result<Reverted, NotUndone> {
        self.rewinds().map_err(NotUndone::Unchanged)?;
        let Self::Release(memory) = self else {
            return Ok(Reverted::default());
        };
        let mut all = Reverted::default();
        for (at, layer) in own.iter().enumerate() {
            let undone = Self::undo(memory, layer, revert).map_err(|error| match at {
                0 => error,
                _ => NotUndone::InPart(error.into()),
            })?;
            all.dropped += undone.dropped;
            all.copied += undone.copied;
        }
        Ok(all)
    }

    /// Puts the memory on the layers `onto` names, one for each region: how
    /// many pages were given up and how many copied over, which are together
    /// those that differ.
    pub fn rebase(&self, onto: &[Onto], revert: Revert) -> Result<Reverted, NotUndone> {
        self.rewinds().map_err(NotUndone::Unchanged)?;
        let Self::Release(memory) = self else {
            return Ok(Reverted::default());
        };
        let mut all = Reverted::default();
        for (at, region) in onto.iter().enumerate() {
            let refused = |why: anyhow::Error| match at {
                0 => NotUndone::Unchanged(why),
                _ => NotUndone::InPart(why),
            };
            let undone = memory
                .rebase(&region.own, &region.over, &region.new, revert)
                .context("the host module cannot put the machine's memory on other layers")
                .map_err(&refused)?
                .map_err(|not| match not {
                    not @ RebaseFailure::FrozenSince(_) => NotUndone::InPart(not.into()),
                    not => refused(
                        anyhow::Error::new(not).context("its memory cannot be put on those layers"),
                    ),
                })?;
            all.dropped += undone.dropped;
            all.copied += undone.copied;
        }
        Ok(all)
    }

    fn undo(memory: &Memory, own: &MemoryLayerName, revert: Revert) -> Result<Reverted, NotUndone> {
        match memory.revert(Some(own), revert) {
            Ok(Ok(reverted)) => Ok(reverted),
            Ok(Err(not @ RevertFailure::NoSuchLayer(_))) => Err(NotUndone::Unchanged(
                anyhow::Error::new(not)
                    .context("its memory was frozen again since, or is another's"),
            )),
            Ok(Err(not)) => Err(NotUndone::InPart(not.into())),
            Err(error) if error.raw_os_error() == Some(libc::ENOTTY) => Ok(Reverted {
                dropped: memory
                    .release(0, memory.size().0 / PAGE)
                    .context("the host module cannot give up what the machine wrote")
                    .map_err(NotUndone::InPart)?,
                copied: 0,
            }),
            Err(error) => Err(NotUndone::InPart(
                anyhow::Error::new(error)
                    .context("the host module cannot undo what the machine wrote"),
            )),
        }
    }

    pub fn give_back(&self, offset: u64, length: u64) -> u64 {
        match self {
            Self::Punch(file) => {
                let (Ok(start), Ok(size)) = (i64::try_from(offset), i64::try_from(length)) else {
                    return 0;
                };
                // SAFETY: fallocate takes an open descriptor and plain numbers.
                let done = unsafe {
                    libc::fallocate(
                        file.as_raw_fd(),
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        start,
                        size,
                    )
                };
                if done == 0 {
                    length
                } else {
                    tracing::warn!(error = %std::io::Error::last_os_error(), "cannot give memory back to the host");
                    0
                }
            }
            Self::Release(memory) => {
                let first = offset.div_ceil(PAGE);
                let end = (offset + length) / PAGE;
                if end <= first {
                    return 0;
                }
                match memory.release(first, end - first) {
                    Ok(pages) => pages * PAGE,
                    Err(error) => {
                        tracing::warn!(%error, "the host module cannot take memory back");
                        0
                    }
                }
            }
        }
    }
}

/// Takes the memory from the host module: open on a module of ABI 2 or
/// later, so that the worker may go on laying the machine's memory into it
/// with write() until the machine first runs ([`Giver::seal`]); plainly,
/// sealed at once, on a module of ABI 1.
fn module(name: &MemoryName, size: u64) -> anyhow::Result<(File, u64, Memory)> {
    let open = matches!(virtax_host_module::module_abi(), Ok(Some(abi)) if abi >= 2);
    let taken = match open {
        true => Memory::take_open(name),
        false => Memory::take(name),
    };
    let memory = taken
        .with_context(|| format!("cannot reach the host module for the memory {name}"))?
        .map_err(|missing| anyhow::anyhow!("the host module has no memory {}", missing.memory))?;
    anyhow::ensure!(
        memory.size().0 >= size,
        "the memory {name} holds {} bytes, less than the machine's {size}",
        memory.size().0
    );
    Ok((memory.file().try_clone()?, memory.size().0, memory))
}

pub struct Made {
    pub guest: GuestMemoryMmap,
    pub growth: Option<Region>,
    pub giver: Arc<Giver>,
}

pub fn make(backing: &Backing, size: u64, more: u64) -> anyhow::Result<Made> {
    let mut more = more;
    let whole = size + more;
    let (file, giver) = match backing {
        Backing::Plain => {
            let file = Arc::new(plain(whole)?);
            (file.clone(), Giver::Punch(file))
        }
        Backing::Module(name) => {
            let (file, held, memory) = module(name, size)?;
            more = more.min((held - size) / BLOCK * BLOCK);
            (Arc::new(file), Giver::Release(Arc::new(memory)))
        }
        Backing::File(file) => {
            let length = file.metadata()?.len();
            anyhow::ensure!(
                length >= whole,
                "the memory's file holds {length} bytes, less than the machine's {whole}"
            );
            (file.clone(), Giver::Punch(file.clone()))
        }
    };
    let giver = Arc::new(giver);
    let growth = (more > 0).then(|| Region {
        at: arch::growth(size),
        size: more,
        file: file.clone(),
        offset: size,
        giver: giver.clone(),
    });
    let stretches = arch::ram(size)
        .into_iter()
        .chain(growth.as_ref().map(|growth| Stretch {
            at: growth.at,
            size: growth.size,
            offset: growth.offset,
        }));
    let regions = stretches
        .map(|Stretch { at, size, offset }| {
            let mapping = MmapRegion::from_file(
                FileOffset::from_arc(file.clone(), offset),
                usize::try_from(size)?,
            )?;
            GuestRegionMmap::new(mapping, GuestAddress(at))
                .context("a stretch of memory does not fit its place")
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Made {
        guest: GuestMemoryMmap::from_regions(regions)?,
        growth,
        giver,
    })
}

pub fn register(vm: &VmFd, memory: &GuestMemoryMmap) -> anyhow::Result<()> {
    for (slot, region) in memory.iter().enumerate() {
        let entry = kvm_userspace_memory_region {
            slot: u32::try_from(slot)?,
            flags: 0,
            guest_phys_addr: region.start_addr().0,
            memory_size: region.len(),
            userspace_addr: region.as_ptr().addr() as u64,
        };
        // SAFETY: the region is a live mapping of memory held by the machine for as long as the VM exists.
        unsafe { vm.set_user_memory_region(entry) }?;
    }
    Ok(())
}

pub struct Shown {
    _mapping: Arc<Mapping>,
}

pub fn show_readonly(
    vm: &VmFd,
    slot: u32,
    mapping: Arc<Mapping>,
    at: u64,
) -> anyhow::Result<Shown> {
    let entry = kvm_userspace_memory_region {
        slot,
        flags: kvm_bindings::KVM_MEM_READONLY,
        guest_phys_addr: at,
        memory_size: mapping.bytes(),
        userspace_addr: mapping.address().addr() as u64,
    };
    // SAFETY: the mapping is kept in Shown, which the machine holds for as long as the VM exists.
    unsafe { vm.set_user_memory_region(entry) }?;
    Ok(Shown { _mapping: mapping })
}

pub fn shared(memory: &GuestMemoryMmap) -> Vec<VhostUserMemoryRegionInfo> {
    memory
        .iter()
        .filter_map(|region| {
            let file = region.file_offset()?;
            Some(VhostUserMemoryRegionInfo {
                guest_phys_addr: region.start_addr().0,
                memory_size: region.len(),
                userspace_addr: region.as_ptr().addr() as u64,
                mmap_offset: file.start(),
                mmap_handle: file.file().as_raw_fd(),
            })
        })
        .collect()
}
