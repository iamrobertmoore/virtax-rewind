use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use virtax_machine::Bytes;

use crate::abi::{self, Plain};
use crate::failures::{
    Error, FrozenSince, LayerExists, LayerIncomplete, NoSuchLayer, NoSuchMemory, RebaseFailure,
    RevertFailure, Unencodable, unknown,
};
use crate::names::{MemoryLayerName, MemoryName, decoded};
use crate::{MEMORY, open_device};

pub struct Memory {
    file: File,
    size: Bytes,
}

impl Memory {
    pub fn take(memory: &MemoryName) -> io::Result<Result<Self, NoSuchMemory>> {
        Self::take_at(Path::new(MEMORY), memory)
    }

    /// Takes the memory open: [`Control::write`](crate::Control::write) may
    /// go on laying into its regions until [`Memory::seal`], which a vmm
    /// calls before it first runs the machine. An ABI 1 module refuses the
    /// mode (EINVAL).
    pub fn take_open(memory: &MemoryName) -> io::Result<Result<Self, NoSuchMemory>> {
        Self::taken(Path::new(MEMORY), memory, abi::TAKE_OPEN)
    }

    pub fn take_at(device: &Path, memory: &MemoryName) -> io::Result<Result<Self, NoSuchMemory>> {
        Self::taken(device, memory, 0)
    }

    /// Seals an open take: from then on write() refuses the memory's regions.
    /// Returns once no write() into them is in flight. Sealing again, or a
    /// plain take, changes nothing and says it was sealed already.
    pub fn seal(&self) -> io::Result<Sealed> {
        // SAFETY: the ioctl takes no argument, on a descriptor this owns.
        Ok(match unsafe { abi::seal(self.file.as_raw_fd()) }? {
            0 => Sealed::Now,
            _ => Sealed::Already,
        })
    }

    fn taken(
        device: &Path,
        memory: &MemoryName,
        mode: u32,
    ) -> io::Result<Result<Self, NoSuchMemory>> {
        let file = open_device(device)?;
        let mut argument = abi::Take::zeroed();
        argument.memory = memory.encode();
        argument.mode = mode;
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        unsafe { abi::take(file.as_raw_fd(), &mut *argument) }?;
        Ok(match argument.failure {
            abi::NONE => Ok(Self {
                file,
                size: Bytes(argument.size),
            }),
            abi::NO_SUCH_MEMORY => Err(NoSuchMemory {
                memory: memory.clone(),
            }),
            other => return Err(unknown(other)),
        })
    }

    pub fn size(&self) -> Bytes {
        self.size
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn release(&self, first: u64, count: u64) -> io::Result<u64> {
        let mut argument = abi::Release {
            first,
            count,
            released: 0,
        };
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        unsafe { abi::release(self.file.as_raw_fd(), &mut argument) }?;
        Ok(argument.released)
    }

    /// Puts the memory back to its latest freeze, by the pages written since
    /// and not by its size. With `own`, only the region whose own layer has
    /// that name, and nothing when none does. The caller has stopped whatever
    /// writes the memory. A module of an ABI before [`crate::REVERTS`] does
    /// not know the call (ENOTTY).
    pub fn revert(
        &self,
        own: Option<&MemoryLayerName>,
        revert: Revert,
    ) -> io::Result<Result<Reverted, RevertFailure>> {
        let mut argument = abi::Revert {
            own: own.map_or([0; abi::NAME_SIZE], MemoryLayerName::encode),
            dropped: 0,
            copied: 0,
            failure: abi::NONE,
            mode: revert.mode(),
        };
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        unsafe { abi::revert(self.file.as_raw_fd(), &mut argument) }?;
        Ok(match (argument.failure, own) {
            (abi::NONE, _) => Ok(Reverted {
                dropped: argument.dropped,
                copied: argument.copied,
            }),
            (abi::NO_SUCH_LAYER, Some(own)) => Err(RevertFailure::NoSuchLayer(NoSuchLayer {
                layer: own.clone(),
            })),
            (abi::FROZEN_SINCE, _) => Err(RevertFailure::FrozenSince(FrozenSince)),
            (other, _) => return Err(unknown(other)),
        })
    }

    /// Puts the region whose own layer is `own` on the layers of `over`, from
    /// the lowest up, with an own layer named `new` that holds nothing they
    /// do not, and says how many pages it gave back and copied over: those of
    /// the layers that differ, not the memory's. The region stays the same
    /// one, mapped where it was. When it is refused nothing is changed, but
    /// for a freeze that came into it. The caller has stopped whatever writes
    /// the memory.
    /// A module of an ABI before [`crate::REBASES`] does not know the call
    /// (ENOTTY).
    pub fn rebase(
        &self,
        own: &MemoryLayerName,
        over: &[MemoryLayerName],
        new: &MemoryLayerName,
        revert: Revert,
    ) -> Result<Result<Reverted, RebaseFailure>, Error<Unencodable>> {
        if over.len() >= abi::MOST_LAYERS {
            return Err(Error::Failed(Unencodable::Deep));
        }
        let mut argument = abi::Rebase::zeroed();
        argument.own = own.encode();
        argument.new = new.encode();
        argument.mode = revert.mode();
        argument.depth = u32::try_from(over.len()).map_err(|_| Error::Failed(Unencodable::Deep))?;
        for (slot, layer) in argument.over.iter_mut().zip(over) {
            *slot = layer.encode();
        }
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        unsafe { abi::rebase(self.file.as_raw_fd(), &mut *argument) }.map_err(io::Error::from)?;
        let missing = || MemoryLayerName(decoded(&argument.missing));
        Ok(match argument.failure {
            abi::NONE => Ok(Reverted {
                dropped: argument.dropped,
                copied: argument.copied,
            }),
            abi::FROZEN_SINCE => Err(RebaseFailure::FrozenSince(FrozenSince)),
            abi::NO_SUCH_LAYER => Err(RebaseFailure::NoSuchLayer(NoSuchLayer { layer: missing() })),
            abi::LAYER_INCOMPLETE => Err(RebaseFailure::LayerIncomplete(LayerIncomplete {
                layer: missing(),
            })),
            abi::LAYER_EXISTS => Err(RebaseFailure::LayerExists(LayerExists { layer: missing() })),
            other => return Err(unknown(other).into()),
        })
    }
}

/// How [`Memory::revert`] and [`Memory::rebase`] undo a page written since
/// the freeze.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revert {
    /// Gives the page back: the next access faults, and the next write copies
    /// the page below again.
    Drop,
    /// Copies the page below over it and keeps it mapped, writable as it was:
    /// it costs a copy now and a page of memory from then on, and no fault.
    /// A page this cannot be done for at once is given back.
    Copy,
}

impl Revert {
    fn mode(self) -> u32 {
        match self {
            Self::Drop => abi::REVERT_DROP,
            Self::Copy => abi::REVERT_COPY,
        }
    }
}

/// How many pages [`Memory::revert`] or [`Memory::rebase`] gave back, and how
/// many it copied over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reverted {
    pub dropped: u64,
    pub copied: u64,
}

/// What [`Memory::seal`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sealed {
    /// This call sealed the take.
    Now,
    /// The take was sealed already: a plain take, or one sealed before.
    Already,
}
