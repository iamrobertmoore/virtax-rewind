//! What was written to a volume since its live layer was made, undone in the
//! same layer. A machine that goes back to its latest point where it runs has
//! disks whose live layers were empty at that point: one record at the end of
//! such a layer's log says that it holds nothing any more, however much it
//! wrote, and it reads as the frozen layers below. The layer keeps its name and
//! its log, so nobody else is told; the cluster and the pool have a volume that
//! was written, and what it gave up is given back like any data written over.
//!
//! A machine may go to any other point too, whose disk is a frozen volume of
//! its own, over other layers. The volume keeps its own frozen layers under it,
//! and reads as the other does: where the two read alike the live layer gives
//! up what it holds, and gets what the other has at every sector else.

use std::collections::BTreeMap;
use std::fs::File;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use super::cluster::{LayerName, VolumeName};
use super::disk::{Chain, Disk};
use super::engine::Engine;
use super::engine::refuse_frozen_unplaced;
use super::extents::{Piece, Place};
use super::layer::{Layer, Write};
use super::{DiskError, EngineError, SECTOR};

/// How much is read and appended at a time.
const STEP: u64 = 256 << 10;

/// The file beside the layers that says one of them has, or had, a record that
/// a layer holds nothing somewhere. Builds before this one take such a record
/// for the end of the log, and lose what was written after it, so whoever puts
/// one of them back looks for this file first.
pub const MARK: &str = "undone-in-place";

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

/// What a disk reads as: the layers it was undone to last, but for what was
/// written since.
pub(super) struct Stands {
    pub(super) runs: Runs,
    on: Vec<Arc<Layer>>,
}

impl Stands {
    pub(super) fn on(&self) -> impl Iterator<Item = &LayerName> {
        self.on.iter().map(|layer| &layer.name)
    }
}

/// The frozen layers of another volume, opened for a disk to be undone to.
pub(super) struct Onto {
    volume: VolumeName,
    layers: Vec<Arc<Layer>>,
}

impl Onto {
    pub(super) fn layers(&self) -> impl Iterator<Item = &LayerName> {
        self.layers.iter().map(|layer| &layer.name)
    }
}

/// The layers of only one of two chains, or over one that is: two disks that
/// stand on them read the same wherever none of these has anything. A layer
/// that holds nothing is passed over, as a chain may have lost it since.
fn apart<'a>(one: &'a [Arc<Layer>], other: &'a [Arc<Layer>]) -> impl Iterator<Item = &'a Layer> {
    let holding = |layers: &'a [Arc<Layer>]| {
        let layers = layers.iter().filter(|layer| !layer.holds_nothing());
        layers.map(|layer| &**layer).collect::<Vec<_>>()
    };
    let (one, other) = (holding(one), holding(other));
    let same = one.iter().zip(&other).take_while(|(a, b)| a.name == b.name);
    let same = same.count();
    let mut apart = one[same..].to_vec();
    apart.extend(&other[same..]);
    apart.into_iter()
}

/// Which layer sectors are read from, in the order of the sectors: none where
/// they read as zeros. What a frozen layer has at a sector is always the same.
#[derive(Default)]
struct Sources<'a>(Vec<(u64, u64, Option<&'a LayerName>)>);

impl<'a> Sources<'a> {
    /// Of all that `runs` names, in `layers` from the top one down.
    fn add(&mut self, layers: &[&'a Layer], runs: &Runs) {
        let mut pieces = Vec::new();
        for (from, to) in &runs.0 {
            let mut holes = vec![(*from, to - from)];
            for layer in layers {
                pieces.clear();
                for (sector, sectors) in holes.drain(..) {
                    layer.pieces(sector, sectors, &mut pieces);
                }
                for piece in &pieces {
                    match *piece {
                        Piece::Hole { sector, sectors } => holes.push((sector, sectors)),
                        Piece::Found {
                            sector,
                            sectors,
                            place,
                        } => {
                            let of = matches!(place, Place::Data(_)).then_some(&layer.name);
                            self.0.push((sector, sector + sectors, of));
                        }
                    }
                }
                if holes.is_empty() {
                    break;
                }
            }
            let zeros = |(sector, sectors)| (sector, sector + sectors, None);
            self.0.extend(holes.into_iter().map(zeros));
        }
    }

    /// Where the two, which are of the same sectors, are not of one source.
    fn differ(mut self, mut other: Self) -> Runs {
        self.0.sort_unstable_by_key(|(from, ..)| *from);
        other.0.sort_unstable_by_key(|(from, ..)| *from);
        let mut runs = Runs::default();
        let (mut one, mut two) = (self.0.iter().peekable(), other.0.iter().peekable());
        while let (Some((from, to, of)), Some((start, end, then))) = (one.peek(), two.peek()) {
            let (since, until) = (*from.max(start), *to.min(end));
            if of != then && since < until {
                runs.add(since, until - since);
            }
            if *to == until {
                one.next();
            }
            if *end == until {
                two.next();
            }
        }
        runs
    }
}

fn down(layers: &[Arc<Layer>]) -> Vec<&Layer> {
    layers.iter().rev().map(|layer| &**layer).collect()
}

/// What a volume has written since its latest freeze, or since that was
/// undone last: with another volume to be undone to, what differs from that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Since {
    pub live: LayerName,
    pub top: Option<LayerName>,
    pub bytes: u64,
    /// Of those, the bytes that have to be copied.
    pub copies: u64,
}

/// What an undo came to: the bytes it undid, and those left for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Undone {
    pub bytes: u64,
    pub left: u64,
}

/// Whether a disk over `frozen` reads as one of `onto` once its live layer
/// holds nothing.
fn alike(frozen: &[Arc<Layer>], onto: &[Arc<Layer>]) -> bool {
    apart(frozen, onto).next().is_none()
}

/// All that `layers` hold anything of.
fn held<'a>(layers: impl Iterator<Item = &'a Layer>, size: u64) -> Runs {
    let (mut runs, mut pieces) = (Runs::default(), Vec::new());
    for layer in layers {
        pieces.clear();
        layer.pieces(0, size / SECTOR, &mut pieces);
        for piece in &pieces {
            if let Piece::Found {
                sector, sectors, ..
            } = *piece
            {
                runs.add(sector, sectors);
            }
        }
    }
    runs
}

impl Disk {
    /// Where the disk does not read as `onto` does. That is in all it wrote
    /// since it was undone last, and in all that a layer of only one of what
    /// it stands on and `onto` has: but for what is read from the same layer
    /// in both, and what is zeros in both, as where a new file system is still
    /// being zeroed. One that is to read as its own frozen layers do differs
    /// from them in its live layer alone, whatever it was undone to; and one
    /// never undone to others since that layer was made, or opened again,
    /// stands on its frozen layers and has all it wrote in the live one.
    fn since(&self, chain: &Chain, onto: &[Arc<Layer>]) -> Runs {
        let kept = self.since.lock().unwrap_or_else(PoisonError::into_inner);
        let stands = kept.as_ref().filter(|_| !alike(&chain.frozen, onto));
        // What it has is in its own layers wherever it wrote since: as after
        // an undo that did not end, which left some of it as it was.
        let own: Vec<&Layer> = chain.top_down().map(|layer| &**layer).collect();
        let parts = match stands {
            Some(stands) => {
                let mut below = held(apart(&stands.on, onto), self.size());
                for (from, to) in &stands.runs.0 {
                    below.remove(*from, to - from);
                }
                let since = Runs(stands.runs.0.clone());
                vec![(down(&stands.on), below), (own, since)]
            }
            None => {
                let live = chain.live.as_deref();
                let all = apart(&chain.frozen, onto).chain(live);
                vec![(own, held(all, self.size()))]
            }
        };
        let (mut now, mut then) = (Sources::default(), Sources::default());
        for (layers, runs) in &parts {
            now.add(layers, runs);
            then.add(&down(onto), runs);
        }
        now.differ(then)
    }

    /// Of `runs`, those that have to be copied for the disk to read as `onto`
    /// does: its own frozen layers have something else there.
    fn copies(chain: &Chain, onto: &[Arc<Layer>], runs: &Runs) -> Runs {
        if alike(&chain.frozen, onto) {
            return Runs::default();
        }
        let (mut below, mut then) = (Sources::default(), Sources::default());
        below.add(&down(&chain.frozen), runs);
        then.add(&down(onto), runs);
        below.differ(then)
    }

    /// Reads what `onto` holds at all that `runs` names, for `each` of its
    /// steps, until `until`: false when there are steps left then.
    fn below(
        &self,
        onto: &[Arc<Layer>],
        runs: &Runs,
        until: Instant,
        mut each: impl FnMut(u64, &[u8]) -> Result<(), DiskError>,
    ) -> Result<bool, DiskError> {
        let below = Chain::new(None, onto.to_vec());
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

    /// Undoes what it can by `until`: first all that needs no copy, in one
    /// record where that is all there is, then a step of the rest at a time.
    /// What is undone is kept as each step is, so that another goes on from
    /// there.
    fn undo(
        &self,
        chain: &Chain,
        onto: Vec<Arc<Layer>>,
        until: Instant,
    ) -> Result<Undone, DiskError> {
        // One at a time: what an undo writes must never come after the guest
        // was let run on, and so not after another one said it was done.
        let _one = self.undoing.lock().unwrap_or_else(PoisonError::into_inner);
        let runs = self.since(chain, &onto);
        let all = runs.sectors() * SECTOR;
        let nothing = Undone {
            bytes: 0,
            left: all,
        };
        let left = || self.since.lock().unwrap_or_else(PoisonError::into_inner);
        // What a layer gives up is in that layer: one put on top since has
        // nothing to give up, and what was written would stay under it.
        let only = chain.live.as_ref().map(|live| &live.name);
        if alike(&chain.frozen, &onto) {
            if all > 0 {
                if Instant::now() >= until {
                    return Ok(nothing);
                }
                self.append_to(
                    only,
                    &[Write::Below {
                        sector: 0,
                        sectors: self.size() / SECTOR,
                    }],
                )?;
            }
            *left() = None;
            return Ok(Undone {
                bytes: all,
                left: 0,
            });
        }
        let copies = Self::copies(chain, &onto, &runs);
        let mut below = Runs(runs.0.clone());
        for (from, to) in &copies.0 {
            below.remove(*from, to - from);
        }
        *left() = Some(Stands {
            runs,
            on: onto.clone(),
        });
        if Instant::now() >= until {
            return Ok(nothing);
        }
        let writes = below.0.iter().map(|(from, to)| Write::Below {
            sector: *from,
            sectors: to - from,
        });
        let writes: Vec<_> = writes.collect();
        if !writes.is_empty() {
            self.append_to(only, &writes)?;
            if let Some(left) = &mut *left() {
                for (from, to) in &below.0 {
                    left.runs.remove(*from, to - from);
                }
            }
        }
        let mut bytes = below.sectors() * SECTOR;
        self.below(&onto, &copies, until, |at, was| {
            let len = was.len() as u64;
            match was.iter().all(|byte| *byte == 0) {
                true => self.write_zeroes(at, len)?,
                false => self.write(at, was)?,
            }
            if let Some(left) = &mut *left() {
                left.runs.remove(at / SECTOR, len / SECTOR);
            }
            bytes += len;
            Ok(())
        })?;
        Ok(Undone {
            bytes,
            left: all - bytes,
        })
    }
}

impl Engine {
    /// What `volume` has written since its latest freeze, or since that was
    /// undone last; with `onto`, what is to be written for it to read as that
    /// one does. Changes nothing.
    pub fn since(
        &self,
        volume: &VolumeName,
        onto: Option<&VolumeName>,
    ) -> Result<Since, EngineError> {
        let (disk, chain) = self.writing(volume)?;
        let live = chain
            .live
            .as_ref()
            .ok_or_else(|| EngineError::NoLiveLayer(volume.clone()))?;
        let onto = self.onto(&disk, &chain, onto)?;
        let runs = disk.since(&chain, &onto);
        Ok(Since {
            live: live.name.clone(),
            top: onto.last().map(|layer| layer.name.clone()),
            bytes: runs.sectors() * SECTOR,
            copies: Disk::copies(&chain, &onto, &runs).sectors() * SECTOR,
        })
    }

    /// Reads all that an undo of `volume` would copy, so that this worker's
    /// disk has it by then. Fails when it is not all read by `until`.
    pub fn read_below(
        &self,
        volume: &VolumeName,
        onto: Option<&VolumeName>,
        until: Instant,
    ) -> Result<(), EngineError> {
        let (disk, chain) = self.writing(volume)?;
        let onto = self.onto(&disk, &chain, onto)?;
        let runs = Disk::copies(&chain, &onto, &disk.since(&chain, &onto));
        let whole = disk
            .below(&onto, &runs, until, |_, _| Ok(()))
            .map_err(|error| unread(volume, &error.to_string()))?;
        match whole {
            true => Ok(()),
            false => Err(unread(volume, "it takes too long")),
        }
    }

    /// Undoes what `volume` has written since its latest freeze, which put
    /// `live` on top: it reads as it did then, or, with `onto`, as that frozen
    /// volume does. Its machine is held still. What is not undone by `until`,
    /// and what one that failed did not come to, is left for the next. The
    /// volume is opened here if it is not: its machine's vmm comes back to a
    /// storage server that started again only as the machine runs on, and that
    /// waits for this.
    pub fn undo(
        &self,
        volume: &VolumeName,
        live: &LayerName,
        onto: Option<&VolumeName>,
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
        let onto = self.onto(&disk, &chain, onto)?;
        self.leave_mark().map_err(|error| {
            EngineError::Invalid(format!("volume {volume} is not undone: {MARK}: {error}"))
        })?;
        disk.undo(&chain, onto, until).map_err(|error| {
            EngineError::Invalid(format!("volume {volume} is not undone whole: {error}"))
        })
    }

    /// Leaves [`MARK`], safe on the disk before the first such record is.
    fn leave_mark(&self) -> std::io::Result<()> {
        let layers = &self.shared.layers_root;
        let root = layers.parent().unwrap_or(layers);
        let mark = root.join(MARK);
        if mark.try_exists()? {
            return Ok(());
        }
        let made = File::create(&mark).and_then(|file| file.sync_all());
        let made = made.and_then(|()| File::open(root)?.sync_all());
        if made.is_err() {
            // Not there, so that the next one makes it again, and safe.
            let _ = std::fs::remove_file(&mark);
        }
        made
    }

    /// The layers `disk` is to be undone to: those of `volume`, a frozen
    /// volume of the same size, or its own frozen ones. Another volume's are
    /// opened here once, and kept with the disk while it may need them.
    fn onto(
        &self,
        disk: &Disk,
        chain: &Chain,
        volume: Option<&VolumeName>,
    ) -> Result<Vec<Arc<Layer>>, EngineError> {
        let Some(volume) = volume else {
            return Ok(chain.frozen.clone());
        };
        let kept = || disk.onto.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(onto) = kept().as_ref().filter(|onto| onto.volume == *volume) {
            return Ok(onto.layers.clone());
        }
        // Held until the disk has the layers: none is given up meanwhile.
        let ((record, segments), _opening) = self.volume_then_opening(volume)?;
        let refused = |why: String| {
            Err(EngineError::Invalid(format!(
                "volume {} cannot be made to read as {volume}: {why}",
                disk.volume()
            )))
        };
        if let Some(live) = &record.chain.live {
            return refused(format!("it is written still, in layer {live}"));
        }
        if record.size != disk.size() {
            return refused(format!("it has {} bytes, not {}", record.size, disk.size()));
        }
        let mut layers = Vec::with_capacity(record.chain.frozen.len());
        for name in &record.chain.frozen {
            self.refuse_unread(volume, name)?;
            layers.push(self.open_frozen(name, &segments)?);
        }
        refuse_frozen_unplaced(&layers)?;
        *kept() = Some(Onto {
            volume: volume.clone(),
            layers: layers.clone(),
        });
        Ok(layers)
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
