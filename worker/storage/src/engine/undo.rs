//! What was written to a volume since its live layer was made, undone in the
//! same layer. A machine that goes back to its latest point where it runs has
//! disks whose live layers were empty at that point: each sector such a layer
//! has gets what the frozen layers below hold there, appended to its log like
//! any write of the guest. The layer keeps its name and its log, so nobody
//! else is told; the cluster and the pool have a volume that was written.

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::time::Instant;

use super::cluster::{LayerName, VolumeName};
use super::disk::{Chain, Disk};
use super::engine::Engine;
use super::extents::Piece;
use super::{DiskError, EngineError, SECTOR};

/// How much is read and appended at a time.
const STEP: u64 = 256 << 10;

/// Runs of sectors, none touching another: where each starts and ends.
#[derive(Default)]
pub(super) struct Runs(BTreeMap<u64, u64>);

impl Runs {
    pub(super) fn add(&mut self, sector: u64, sectors: u64) {
        let (mut start, mut end) = (sector, sector + sectors);
        while let Some((&from, &to)) = self.0.range(..=end).next_back() {
            if to < start {
                break;
            }
            self.0.remove(&from);
            start = start.min(from);
            end = end.max(to);
        }
        self.0.insert(start, end);
    }

    fn remove(&mut self, sector: u64, sectors: u64) {
        let (start, end) = (sector, sector + sectors);
        while let Some((&from, &to)) = self.0.range(..end).next_back() {
            if to <= start {
                break;
            }
            self.0.remove(&from);
            if from < start {
                self.0.insert(from, start);
            }
            if to > end {
                self.0.insert(end, to);
            }
        }
    }

    fn sectors(&self) -> u64 {
        self.0.iter().map(|(from, to)| to - from).sum()
    }

    /// The runs cut into steps: where each starts, in bytes, and its length.
    fn steps(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.0.iter().flat_map(|(from, to)| {
            let end = to * SECTOR;
            (from * SECTOR..end)
                .step_by(STEP as usize)
                .map(move |at| (at, STEP.min(end - at)))
        })
    }
}

/// What a volume has written since its latest freeze, or since that was
/// undone last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Since {
    pub live: LayerName,
    pub top: Option<LayerName>,
    pub bytes: u64,
}

/// What an undo came to: the bytes it undid, and those left for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Undone {
    pub bytes: u64,
    pub left: u64,
}

impl Disk {
    /// What was written since the live layer was made or undone. A disk whose
    /// layer was never undone here has all of it in the layer's own map.
    fn since(&self, chain: &Chain) -> Runs {
        let kept = self.since.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runs) = &*kept {
            return Runs(runs.0.clone());
        }
        let mut pieces = Vec::new();
        if let Some(live) = &chain.live {
            live.pieces(0, self.size() / SECTOR, &mut pieces);
        }
        let mut runs = Runs::default();
        for piece in pieces {
            if let Piece::Found {
                sector, sectors, ..
            } = piece
            {
                runs.add(sector, sectors);
            }
        }
        runs
    }

    /// Reads what lies below all that `runs` names, for `each` of its steps,
    /// until `until`: false when there are steps left then.
    fn below(
        &self,
        chain: &Chain,
        runs: &Runs,
        until: Instant,
        mut each: impl FnMut(u64, &[u8]) -> Result<(), DiskError>,
    ) -> Result<bool, DiskError> {
        let below = Chain::new(None, chain.frozen.clone());
        let mut bytes = vec![0; STEP as usize];
        for (at, len) in runs.steps() {
            let bytes = &mut bytes[..len as usize];
            if Instant::now() >= until {
                return Ok(false);
            }
            self.read_of(&below, at, bytes)?;
            each(at, bytes)?;
        }
        Ok(true)
    }

    /// Undoes what it can by `until`, a step at a time: what is undone is
    /// kept as each step is, so that another goes on from there.
    fn undo(&self, chain: &Chain, until: Instant) -> Result<Undone, DiskError> {
        // One at a time: what an undo writes must never come after the guest
        // was let run on, and so not after another one said it was done.
        let _one = self.undoing.lock().unwrap_or_else(PoisonError::into_inner);
        let runs = self.since(chain);
        let left = || self.since.lock().unwrap_or_else(PoisonError::into_inner);
        *left() = Some(Runs(runs.0.clone()));
        let mut bytes = 0;
        self.below(chain, &runs, until, |at, was| {
            let len = was.len() as u64;
            match was.iter().all(|byte| *byte == 0) {
                true => self.write_zeroes(at, len)?,
                false => self.write(at, was)?,
            }
            if let Some(left) = &mut *left() {
                left.remove(at / SECTOR, len / SECTOR);
            }
            bytes += len;
            Ok(())
        })?;
        Ok(Undone {
            bytes,
            left: runs.sectors() * SECTOR - bytes,
        })
    }
}

impl Engine {
    /// What `volume` has written since its latest freeze, or since that was
    /// undone last. Changes nothing.
    pub fn since(&self, volume: &VolumeName) -> Result<Since, EngineError> {
        let (disk, chain) = self.writing(volume)?;
        let live = chain
            .live
            .as_ref()
            .ok_or_else(|| EngineError::NoLiveLayer(volume.clone()))?;
        Ok(Since {
            live: live.name.clone(),
            top: chain.frozen.last().map(|layer| layer.name.clone()),
            bytes: disk.since(&chain).sectors() * SECTOR,
        })
    }

    /// Reads what lies below all that `volume` has written since, so that this
    /// worker's disk has it when it is undone. Fails when it is not all read
    /// by `until`.
    pub fn read_below(&self, volume: &VolumeName, until: Instant) -> Result<(), EngineError> {
        let (disk, chain) = self.writing(volume)?;
        let runs = disk.since(&chain);
        let whole = disk
            .below(&chain, &runs, until, |_, _| Ok(()))
            .map_err(|error| unread(volume, &error.to_string()))?;
        match whole {
            true => Ok(()),
            false => Err(unread(volume, "it takes too long")),
        }
    }

    /// Undoes what `volume` has written since its latest freeze, which put
    /// `live` on top: it reads as it did then. Its machine is held still.
    /// What is not undone by `until`, and what one that failed did not come
    /// to, is left for the next. The volume is opened here if it is not: its
    /// machine's vmm comes back to a storage server that started again only
    /// as the machine runs on, and that waits for this.
    pub fn undo(
        &self,
        volume: &VolumeName,
        live: &LayerName,
        until: Instant,
    ) -> Result<Undone, EngineError> {
        self.warm(volume)?;
        let (disk, chain) = self.writing(volume)?;
        match &chain.live {
            Some(now) if now.name == *live => {}
            Some(now) => {
                return Err(EngineError::Invalid(format!(
                    "volume {volume} writes to layer {} now, not to {live}",
                    now.name
                )));
            }
            None => return Err(EngineError::NoLiveLayer(volume.clone())),
        }
        disk.undo(&chain, until).map_err(|error| {
            EngineError::Invalid(format!("volume {volume} is not undone whole: {error}"))
        })
    }

    fn writing(
        &self,
        volume: &VolumeName,
    ) -> Result<(std::sync::Arc<Disk>, std::sync::Arc<Chain>), EngineError> {
        let disk = self
            .disk(volume)
            .ok_or_else(|| EngineError::NotWarm(volume.clone()))?;
        let chain = disk.chain();
        if chain.live.as_ref().is_some_and(|live| live.is_released()) {
            return Err(EngineError::Invalid(format!(
                "the live layer of volume {volume} is let go for a switch"
            )));
        }
        Ok((disk, chain))
    }
}

fn unread(volume: &VolumeName, error: &str) -> EngineError {
    EngineError::Invalid(format!(
        "what lies below the writes of volume {volume} was not read: {error}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_that_touch_or_overlap_are_one() {
        let mut runs = Runs::default();
        for (sector, sectors) in [(10, 5), (30, 5), (15, 3), (8, 2), (50, 1), (17, 14)] {
            runs.add(sector, sectors);
        }
        assert_eq!(runs.0, BTreeMap::from([(8, 35), (50, 51)]));
        assert_eq!(runs.sectors(), 28);
        runs.add(0, 100);
        assert_eq!(runs.0, BTreeMap::from([(0, 100)]));
    }

    #[test]
    fn what_is_taken_out_of_runs_leaves_the_rest() {
        let mut runs = Runs(BTreeMap::from([(0, 10), (20, 30), (40, 50)]));
        runs.remove(10, 10);
        assert_eq!(runs.sectors(), 30, "nothing of it is there");
        runs.remove(4, 2);
        assert_eq!(
            runs.0,
            BTreeMap::from([(0, 4), (6, 10), (20, 30), (40, 50)])
        );
        runs.remove(8, 37);
        assert_eq!(runs.0, BTreeMap::from([(0, 4), (6, 8), (45, 50)]));
        runs.remove(0, 60);
        assert_eq!(runs.sectors(), 0);
    }

    #[test]
    fn a_run_is_cut_into_steps_that_make_it_up() {
        let mut runs = Runs::default();
        runs.add(1, 2 * STEP / SECTOR);
        let steps: Vec<_> = runs.steps().collect();
        assert_eq!(
            steps,
            [(SECTOR, STEP), (SECTOR + STEP, STEP)],
            "from the run's own start"
        );
    }
}
