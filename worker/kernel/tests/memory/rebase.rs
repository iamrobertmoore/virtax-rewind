use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{
    Control, FrozenSince, MemoryLayerName, PAGE, RebaseFailure, Region, Revert, Reverted, Under,
};
use virtax_machine::Bytes;

use crate::common::{Base, base_page, forgotten, freeze, frozen_layer, layer, mapped, removed};
use crate::freeze::{held_within, mapped_again, unmap};
use crate::mapping::Mapping;

const MIB: u64 = 1 << 20;
const BOTH: [Revert; 2] = [Revert::Drop, Revert::Copy];

/// A point of a tree: the layers under it, from the lowest up, and byte 100
/// of each page of a memory frozen there.
#[derive(Clone)]
struct Point {
    layers: Vec<MemoryLayerName>,
    seen: Vec<u8>,
}

struct Chance(u64);

impl Chance {
    fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % most
    }
}

fn under(region: &Region) -> Vec<MemoryLayerName> {
    region
        .chain
        .under
        .iter()
        .map(|under| match under {
            Under::Provided(name) | Under::Shared(name) => name.clone(),
        })
        .collect()
}

fn seen(mapping: &Mapping, size: u64) -> Vec<u8> {
    (0..size).map(|index| mapping.page(index)[100]).collect()
}

fn differing(then: &[u8], now: &[u8]) -> Vec<usize> {
    (0..then.len()).filter(|&at| then[at] != now[at]).collect()
}

fn rebased(
    mapping: &Mapping,
    own: &MemoryLayerName,
    over: &[MemoryLayerName],
    revert: Revert,
) -> (MemoryLayerName, Reverted) {
    let new = crate::common::own();
    let told = mapping
        .memory
        .rebase(own, over, &new, revert)
        .expect("the module answers")
        .expect("the layers are there");
    (new, told)
}

fn minor_faults() -> i64 {
    // SAFETY: zeroed is a value of this plain struct, and the call fills it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: the struct lives through the call.
    let answer = unsafe { libc::getrusage(libc::RUSAGE_THREAD, &raw mut usage) };
    assert_eq!(answer, 0);
    usage.ru_minflt
}

/// One memory and another over the same file, each put on any point either
/// made, written, frozen into new points and put back to its latest, a
/// thousand steps at random: after each, every page reads as a model of the
/// tree says, through both mappings of the first.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_memory_put_on_any_point_of_a_tree_reads_as_that_point_did() {
    const BELOW: u64 = 200;
    const SIZE: u64 = 700;
    const STEPS: u32 = 1000;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let base = Base::imported(&control, "rebase-tree", BELOW);
    let mut chance = Chance(0x9e37_79b9_7f4a_7c15 ^ u64::from(run));
    let first: Vec<u8> = (0..SIZE)
        .map(|index| {
            if index < BELOW {
                base_page(index)[100]
            } else {
                0
            }
        })
        .collect();
    let mut points = vec![Point {
        layers: vec![base.layer.clone()],
        seen: first.clone(),
    }];
    let mut machines: Vec<_> = (0..2)
        .map(|which| {
            let (region, mapping) = mapped(
                &control,
                SIZE,
                std::slice::from_ref(&base.layer),
                &format!("rebase-tree-{which}-{run}"),
            );
            let own = region.chain.own.clone();
            (region, mapping, own, 0usize, first.clone())
        })
        .collect();
    let again = mapped_again(&machines[0].1);
    let mut made = Vec::new();
    let (mut sideways, mut froze, mut back) = (0, 0, 0);
    for step in 0..STEPS {
        let which = usize::try_from(chance.below(2)).expect("it is small");
        let (region, mapping, own, on, now) = &mut machines[which];
        for _ in 0..chance.below(4) {
            let from = chance.below(SIZE);
            let byte = u8::try_from(chance.below(255)).expect("it fits") + 1;
            for index in from..SIZE.min(from + 1 + chance.below(90)) {
                mapping.write(index, byte);
                now[usize::try_from(index).expect("it is small")] = byte;
            }
        }
        match chance.below(5) {
            0 if points[*on].layers.len() < 40 && points.len() < 120 => {
                *region = freeze(&control, region);
                *own = region.chain.own.clone();
                made.push(frozen_layer(region));
                points.push(Point {
                    layers: under(region),
                    seen: now.clone(),
                });
                *on = points.len() - 1;
                froze += 1;
            }
            1 => {
                mapping
                    .memory
                    .revert(
                        Some(own),
                        if step % 2 == 0 {
                            Revert::Drop
                        } else {
                            Revert::Copy
                        },
                    )
                    .expect("the module reverts")
                    .expect("the own layer is the new one");
                now.clone_from(&points[*on].seen);
                back += 1;
            }
            _ => {
                let to = usize::try_from(chance.below(points.len() as u64)).expect("it is small");
                let how = BOTH[usize::try_from(chance.below(2)).expect("it is small")];
                (*own, _) = rebased(mapping, own, &points[to].layers, how);
                *on = to;
                now.clone_from(&points[to].seen);
                sideways += 1;
            }
        }
        for (which, (_, mapping, _, on, now)) in machines.iter().enumerate() {
            assert_eq!(
                differing(now, &seen(mapping, SIZE)),
                Vec::<usize>::new(),
                "step {step}, memory {which} on point {on}"
            );
        }
        if step % 20 == 0 {
            for index in 0..SIZE {
                assert_eq!(
                    again.read(index),
                    machines[0].1.page(index)[0],
                    "page {index}"
                );
            }
        }
    }
    unmap(again, &machines[0].1);
    println!(
        "virtax-try: {STEPS} steps over a tree of {} points, two memories: {sideways} rebases, {back} reverts, {froze} freezes, every page as the model says",
        points.len()
    );
    removed(
        &control,
        machines
            .into_iter()
            .map(|(region, mapping, ..)| (region, mapping))
            .collect(),
    );
    forgotten(&control, made.iter().rev());
    base.forgotten(&control);
}

/// Only the pages of the layers that differ are unmapped: the rest are read
/// with no fault.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_rebase_leaves_what_both_points_share_mapped() {
    const SIZE: u64 = 4096;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("rebase-shared-{run}"));
    for index in 0..SIZE {
        mapping.write(index, 0x11);
    }
    let region = freeze(&control, &region);
    let root = under(&region);
    for index in 0..100 {
        mapping.write(index, 0x22);
    }
    let region = freeze(&control, &region);
    let left = under(&region);
    let (own, told) = rebased(&mapping, &region.chain.own, &root, Revert::Drop);
    assert_eq!(told.dropped, 100, "the branch given up");
    for index in 50..200 {
        mapping.write(index, 0x33);
    }
    assert_eq!(
        control
            .regions()
            .expect("the regions are listed")
            .expect("this module lists them")
            .iter()
            .find(|listed| listed.region == region.name)
            .map(|listed| listed.own.clone()),
        Some(own)
    );
    let region = freeze(&control, &region);
    let right = under(&region);
    assert_eq!(right[..1], root[..], "the new branch leaves from the root");
    for index in 1000..1010 {
        mapping.write(index, 0x44);
    }
    assert_eq!(
        differing(&vec![0x11; 40], &seen(&mapping, 40)),
        Vec::<usize>::new()
    );
    let all: u64 = (0..SIZE)
        .map(|index| u64::from(mapping.page(index)[100]))
        .sum();
    assert_ne!(all, 0);
    let (_, told) = rebased(&mapping, &region.chain.own, &left, Revert::Copy);
    assert_eq!(
        (told.dropped, told.copied),
        (200, 10),
        "both branches, and what was written since"
    );
    let before = minor_faults();
    for index in (200..1000).chain(1010..SIZE) {
        assert_eq!(mapping.page(index)[100], 0x11);
    }
    let faults = minor_faults() - before;
    assert!(faults < 8, "{faults} faults on pages both points share");
    let is = |index: u64| if index < 100 { 0x22 } else { 0x11 };
    assert!((0..SIZE).all(|index| mapping.page(index)[100] == is(index)));
    println!(
        "virtax-try: a rebase between two branches unmapped their 210 pages of {SIZE}, and the rest took {faults} faults"
    );
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&left[1], &right[1], &root[0]]);
}

/// Copied over, the pages written since stay mapped and are written again
/// with no fault; neither point's own pages change.
#[test]
#[ignore = "needs root and the host module loaded"]
fn pages_a_rebase_copies_over_are_written_again_without_a_fault() {
    const SIZE: u64 = 512;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("rebase-kept-{run}"));
    let mut region = freeze(&control, &region);
    let root = under(&region);
    let mut branches = Vec::new();
    for byte in [0x11u8, 0x22] {
        region = branch(&control, &mapping, &region, &root, SIZE / 2, SIZE, byte);
        branches.push(under(&region));
    }
    let is = |byte: u8| -> Vec<u8> {
        (0..SIZE)
            .map(|index| if index % 2 == 0 { byte } else { 0 })
            .collect()
    };
    let mut own = region.chain.own.clone();
    let mut faults = Vec::new();
    for how in BOTH {
        for (layers, byte) in branches.iter().zip([0x11u8, 0x22]).cycle().take(6) {
            for index in 0..SIZE {
                mapping.write(index, 0x33);
            }
            let (new, told) = rebased(&mapping, &own, layers, how);
            own = new;
            assert_eq!(told.dropped + told.copied, SIZE);
            assert_eq!(told.copied, if how == Revert::Copy { SIZE } else { 0 });
            let before = minor_faults();
            for index in 0..SIZE {
                mapping.write(index, 0x44);
            }
            faults.push(minor_faults() - before);
            (own, _) = rebased(&mapping, &own, layers, how);
            assert_eq!(
                differing(&is(byte), &seen(&mapping, SIZE)),
                Vec::<usize>::new()
            );
        }
    }
    println!("virtax-try: faults writing {SIZE} pages again after a rebase: {faults:?}");
    assert!(faults[..6].iter().all(|faults| *faults >= SIZE as i64));
    assert!(faults[6..].iter().all(|faults| *faults < 8), "{faults:?}");
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&branches[0][1], &branches[1][1], &root[0]]);
}

/// A freeze that comes into a rebase that keeps the own layer keeps what is
/// left of it for the point it makes, and the rebase says it was overtaken.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_rebase_a_freeze_comes_into_says_so_and_leaves_the_new_layer_alone() {
    crate::away::test_hooks();
    const SIZE: u64 = 512;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("rebase-overtaken-{run}"));
    let region = freeze(&control, &region);
    let root = under(&region);
    for index in 0..SIZE {
        mapping.write(index, 0x22);
    }
    let hook = crate::away::hook("hold_reverted");
    std::fs::write(&hook, "1\n").expect("the module holds the next revert");
    let new = crate::common::own();
    let (answer, held, region) = std::thread::scope(|scope| {
        let rebasing = scope.spawn(|| {
            mapping
                .memory
                .rebase(&region.chain.own, &root, &new, Revert::Copy)
        });
        let held = held_within("hold_reverted", Duration::from_secs(10));
        let region = freeze(&control, &region);
        mapping.write(SIZE - 1, 0x33);
        std::fs::write(&hook, "0\n").expect("the module lets its hook go");
        (rebasing.join().expect("the rebase ends"), held, region)
    });
    assert!(held, "the rebase was held after its first group");
    assert!(
        matches!(
            answer.expect("the module answers"),
            Err(RebaseFailure::FrozenSince(FrozenSince))
        ),
        "it says a freeze came"
    );
    assert_eq!(mapping.page(0)[100], 0, "the first group was undone");
    assert_eq!(mapping.page(SIZE - 2)[100], 0x22, "the rest was not");
    assert_eq!(
        mapping.page(SIZE - 1)[100],
        0x33,
        "what was written since the new freeze stays"
    );
    let second = frozen_layer(&region);
    assert_eq!(second, new, "the layer kept went by its new name");
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&second, &root[0]]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_rebase_that_is_refused_changes_nothing() {
    const SIZE: u64 = 128;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let base = Base::imported(&control, "rebase-refused", SIZE);
    let (region, mapping) = mapped(
        &control,
        SIZE,
        std::slice::from_ref(&base.layer),
        &format!("rebase-refused-{run}"),
    );
    let region = freeze(&control, &region);
    let root = under(&region);
    for index in 0..SIZE {
        mapping.write(index, 0x22);
    }
    let now = seen(&mapping, SIZE);
    let (other, others) = mapped(
        &control,
        SIZE,
        &root,
        &format!("rebase-refused-other-{run}"),
    );
    let none = layer(&format!("rebase-none-{run}"));
    let own = region.chain.own.clone();
    let refused = |own: &MemoryLayerName, over: &[MemoryLayerName], new: &MemoryLayerName| {
        mapping
            .memory
            .rebase(own, over, new, Revert::Copy)
            .expect("the module answers")
    };
    for wrong in [&none, &other.chain.own] {
        assert!(
            matches!(refused(wrong, &root, &crate::common::own()), Err(RebaseFailure::NoSuchLayer(none)) if none.layer == *wrong),
            "a region goes by the own layer it has"
        );
    }
    let mut lacking = root.clone();
    lacking.push(none.clone());
    assert!(
        matches!(refused(&own, &lacking, &crate::common::own()), Err(RebaseFailure::NoSuchLayer(missing)) if missing.layer == none)
    );
    assert!(
        matches!(refused(&own, &root, &root[1]), Err(RebaseFailure::LayerExists(there)) if there.layer == root[1])
    );
    let part = layer(&format!("rebase-part-{run}"));
    control
        .receive(&part, Bytes(SIZE * PAGE))
        .expect("the module answers")
        .expect("the layer is new");
    let mut filling = root.clone();
    filling.push(part.clone());
    assert!(
        matches!(refused(&own, &filling, &crate::common::own()), Err(RebaseFailure::LayerIncomplete(part_of)) if part_of.layer == part)
    );
    // Another memory's own layer, still written, and a layer of a file that
    // only one of the two has under it.
    for over in [std::slice::from_ref(&other.chain.own), &root[1..]] {
        assert!(
            mapping
                .memory
                .rebase(&own, over, &crate::common::own(), Revert::Copy)
                .is_err()
        );
    }
    assert_eq!(differing(&now, &seen(&mapping, SIZE)), Vec::<usize>::new());
    assert_eq!(
        control
            .regions()
            .expect("listed")
            .expect("listed")
            .iter()
            .find(|listed| listed.region == region.name)
            .map(|listed| listed.own.clone()),
        Some(own)
    );
    println!("virtax-try: a refused rebase changes nothing");
    removed(&control, vec![(region, mapping), (other, others)]);
    forgotten(&control, [&root[1], &part]);
    base.forgotten(&control);
}

/// Two branches of 8 MiB each, a third of it held in memory: threads write
/// while the memory goes from one to the other. No page ever reads as
/// neither, and at rest each is whole.
#[test]
#[ignore = "needs root and the host module loaded"]
fn rebases_under_writing_threads_and_put_away_pages_leave_the_point_once_they_stop() {
    const SIZE: u64 = 8 * MIB / PAGE;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let file = crate::away::File::made("rebase-race", 256 * MIB);
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("rebase-race-{run}"));
    let mut region = freeze(&control, &region);
    let root = under(&region);
    let mut branches = Vec::new();
    for byte in [0x11u8, 0x33] {
        rebased(&mapping, &region.chain.own, &root, Revert::Drop);
        for index in 0..SIZE {
            mapping.write(index, byte);
        }
        region = freeze(&control, &region);
        branches.push((under(&region), byte));
    }
    let away = crate::away::put_away(&control, &file, 8 * MIB);
    let stop = AtomicBool::new(false);
    let address = mapping.address();
    let mut own = region.chain.own.clone();
    let rebases = std::thread::scope(|scope| {
        for thread in 0..3u64 {
            let (stop, address) = (&stop, &address);
            scope.spawn(move || {
                let mut at = thread * 977;
                while !stop.load(Ordering::Relaxed) {
                    at = (at * 25 + 13 + thread) % SIZE;
                    if at % 3 == 0 {
                        address.write(at, 0x22);
                    }
                    // SAFETY: byte 100 of a page of the live mapping, where every write goes.
                    let read = unsafe {
                        address
                            .0
                            .add(usize::try_from(at * PAGE).expect("it is small") + 100)
                            .read_volatile()
                    };
                    assert!([0x11, 0x22, 0x33].contains(&read), "{read:#x}");
                }
            });
        }
        let until = Instant::now() + Duration::from_secs(4);
        let mut rebases = 0usize;
        while Instant::now() < until {
            (own, _) = rebased(
                &mapping,
                &own,
                &branches[rebases % 2].0,
                BOTH[rebases / 2 % 2],
            );
            rebases += 1;
        }
        stop.store(true, Ordering::Relaxed);
        rebases
    });
    for ((layers, byte), how) in branches.iter().chain(&branches).zip([1, 1, 0, 1]) {
        (own, _) = rebased(&mapping, &own, layers, BOTH[how]);
        assert_eq!(
            differing(
                &vec![*byte; seen(&mapping, SIZE).len()],
                &seen(&mapping, SIZE)
            ),
            Vec::<usize>::new()
        );
    }
    println!(
        "virtax-try: {rebases} rebases under three writing threads, with pages put away, left the point asked for"
    );
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&branches[0].0[1], &branches[1].0[1], &root[0]]);
    drop(away);
}

fn branch(
    control: &Control,
    mapping: &Mapping,
    region: &Region,
    root: &[MemoryLayerName],
    pages: u64,
    size: u64,
    byte: u8,
) -> Region {
    rebased(mapping, &region.chain.own, root, Revert::Drop);
    for which in 0..pages {
        mapping.write(which * (size / pages), byte);
    }
    freeze(control, region)
}

/// What a rebase costs by the pages of the two branches, in a memory of 1
/// GiB, against a new region over the same layers.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_rebase_is_timed_by_the_pages_that_differ() {
    const SIZE: u64 = (1 << 30) / PAGE;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("rebase-timed-{run}"));
    for index in 0..SIZE {
        mapping.write(index, 0x11);
    }
    let mut region = freeze(&control, &region);
    let root = under(&region);
    let mut made = Vec::new();
    for pages in [100u64, 1000, 10_000, 100_000] {
        region = branch(&control, &mapping, &region, &root, pages, SIZE, 0x22);
        let left = under(&region);
        region = branch(&control, &mapping, &region, &root, pages, SIZE, 0x33);
        let right = under(&region);
        let mut own = region.chain.own.clone();
        let mut took = Vec::new();
        for round in 0..10 {
            for index in (0..SIZE).step_by(8) {
                let _ = mapping.page(index)[100];
            }
            let to = if round % 2 == 0 { &left } else { &right };
            let began = Instant::now();
            let (new, told) = rebased(&mapping, &own, to, Revert::Drop);
            took.push(began.elapsed());
            own = new;
            assert_eq!(told.dropped, pages);
        }
        took.sort();
        println!(
            "virtax-try: a rebase between two branches of {pages} pages each in 1 GiB: {:?}",
            took[took.len() / 2]
        );
        // With as many written since, on the same pages, and then again.
        // The largest is left out: the machine this runs in has 3 GiB.
        for how in BOTH.into_iter().filter(|_| pages <= 10_000) {
            let (mut took, mut wrote) = (Vec::new(), Vec::new());
            for round in 0..10 {
                let began = Instant::now();
                for which in 0..pages {
                    mapping.write(which * (SIZE / pages), 0x44);
                }
                wrote.push(began.elapsed());
                let to = if round % 2 == 0 { &left } else { &right };
                let began = Instant::now();
                let (new, told) = rebased(&mapping, &own, to, how);
                took.push(began.elapsed());
                own = new;
                assert_eq!(told.dropped + told.copied, pages);
            }
            took.sort();
            wrote.sort();
            println!(
                "virtax-try: {how:?}, with those {pages} written since: {:?} (written again in {:?})",
                took[took.len() / 2],
                wrote[wrote.len() / 2]
            );
        }
        rebased(&mapping, &own, &root, Revert::Drop);
        region = freeze(&control, &region);
        made.push(under(&region)[1].clone());
        made.push(left[1].clone());
        made.push(right[1].clone());
    }
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, made.iter().chain(&root));
}
