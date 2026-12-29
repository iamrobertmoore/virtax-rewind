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

    /// Reads what lies below all that `runs` names, for `each` of its steps.
    fn below(
        &self,
        chain: &Chain,
        runs: &Runs,
        mut each: impl FnMut(u64, &[u8]) -> Result<(), DiskError>,
    ) -> Result<(), DiskError> {
        let below = Chain::new(None, chain.frozen.clone());
        let mut bytes = vec![0; STEP as usize];
        for (at, len) in runs.steps() {
            let bytes = &mut bytes[..len as usize];
            self.read_of(&below, at, bytes)?;
            each(at, bytes)?;
        }
        Ok(())
    }

    /// None when it was not done by `until`: nothing is written after.
    fn undo(&self, chain: &Chain, until: Instant) -> Result<Option<u64>, DiskError> {
        // One at a time: what an undo writes must never come after the guest
        // was let run on, and so not after another one said it was done.
        let _one = self.undoing.lock().unwrap_or_else(PoisonError::into_inner);
        let runs = self.since(chain);
        let mut late = false;
        self.below(chain, &runs, |at, bytes| {
            late |= Instant::now() >= until;
            match bytes.iter().all(|byte| *byte == 0) {
                _ if late => Ok(()),
                true => self.write_zeroes(at, bytes.len() as u64),
                false => self.write(at, bytes),
            }
        })?;
        if late {
            return Ok(None);
        }
        // Only once all of it is: an undo that failed is made whole by
        // another.
        *self.since.lock().unwrap_or_else(PoisonError::into_inner) = Some(Runs::default());
        Ok(Some(runs.sectors() * SECTOR))
    }
}

impl Engine {
    /// What `volume` has written since its latest freeze, or since that was
    /// undone last. Unless it is more than `most` bytes, what lies below is
    /// read, so that this worker's disk has it when it is undone. Changes
    /// nothing.
    pub fn since(&self, volume: &VolumeName, most: u64) -> Result<Since, EngineError> {
        let (disk, chain) = self.writing(volume)?;
        let live = chain
            .live
            .as_ref()
            .ok_or_else(|| EngineError::NoLiveLayer(volume.clone()))?;
        let runs = disk.since(&chain);
        let bytes = runs.sectors() * SECTOR;
        if bytes <= most {
            disk.below(&chain, &runs, |_, _| Ok(()))
                .map_err(|error| unread(volume, &error))?;
        }
        Ok(Since {
            live: live.name.clone(),
            top: chain.frozen.last().map(|layer| layer.name.clone()),
            bytes,
        })
    }

    /// Undoes what `volume` has written since its latest freeze, which put
    /// `live` on top: it reads as it did then. Its machine is held still.
    /// Answers how many bytes that was. One that failed, or was not done by
    /// `until`, may have undone a part; asked again, it undoes the rest.
    pub fn undo(
        &self,
        volume: &VolumeName,
        live: &LayerName,
        until: Instant,
    ) -> Result<u64, EngineError> {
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
        let whole = |why: String| {
            EngineError::Invalid(format!("volume {volume} is not undone whole: {why}"))
        };
        disk.undo(&chain, until)
            .map_err(|error| whole(error.to_string()))?
            .ok_or_else(|| whole(String::from("it takes too long")))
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

fn unread(volume: &VolumeName, error: &DiskError) -> EngineError {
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
