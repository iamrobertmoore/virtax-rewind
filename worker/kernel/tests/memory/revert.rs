use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{FrozenSince, Memory, PAGE, Revert, RevertFailure, Reverted};
use virtax_machine::Bytes;

use crate::common::{
    Base, forgotten, freeze, frozen_layer, layer, mapped, memory, own, pages, removed,
};
use crate::freeze::{held_within, mapped_again, unmap};
use crate::mapping::Mapping;

const MIB: u64 = 1 << 20;
const BOTH: [Revert; 2] = [Revert::Drop, Revert::Copy];

fn reverted(mapping: &Mapping, revert: Revert) -> Reverted {
    mapping
        .memory
        .revert(None, revert)
        .expect("the module reverts")
        .expect("no freeze comes meanwhile")
}

/// Every byte of the memory, as the machine sees it.
fn everything(mapping: &Mapping, size: u64) -> Vec<u8> {
    (0..size)
        .flat_map(|index| mapping.page(index).to_vec())
        .collect()
}

fn others(then: &[u8], now: &[u8]) -> Vec<usize> {
    then.chunks(PAGE as usize)
        .zip(now.chunks(PAGE as usize))
        .enumerate()
        .filter(|(_, (then, now))| then != now)
        .map(|(index, _)| index)
        .collect()
}

fn minor_faults() -> i64 {
    // SAFETY: zeroed is a value of this plain struct, and the call fills it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: the struct lives through the call.
    let answer = unsafe { libc::getrusage(libc::RUSAGE_THREAD, &raw mut usage) };
    assert_eq!(answer, 0);
    usage.ru_minflt
}

/// Pages a file's layer has, pages the frozen layer has and pages nothing
/// has, written since the freeze alone, in runs over a group's end and at
/// both ends of the memory: all read as they did, through both mappings, a
/// second time too.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_reverted_memory_is_byte_for_byte_what_its_latest_freeze_held() {
    const BELOW: u64 = 96;
    const SIZE: u64 = 1000;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    for revert in BOTH {
        let label = format!("revert-{revert:?}").to_lowercase();
        let base = Base::imported(&control, &label, BELOW);
        let (region, mapping) = mapped(
            &control,
            SIZE,
            std::slice::from_ref(&base.layer),
            &format!("{label}-{run}"),
        );
        for index in (32..400).step_by(3) {
            mapping.write(index, 0x11);
        }
        let region = freeze(&control, &region);
        let frozen = frozen_layer(&region);
        let then = everything(&mapping, SIZE);
        let again = mapped_again(&mapping);
        let since: Vec<u64> = [0, 1, 50, 95, 96, 97, 500, 999]
            .into_iter()
            .chain(120..200)
            .chain((640..960).step_by(2))
            .collect();
        for round in 0..3u8 {
            for &index in &since {
                mapping.write(index, 0x21 + round);
            }
            for &index in &since {
                assert_eq!(again.read(index), mapping.page(index)[0]);
            }
            assert_eq!(
                others(&then, &everything(&mapping, SIZE)),
                since
                    .iter()
                    .map(|&index| index as usize)
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            let told = reverted(&mapping, revert);
            assert_eq!(told.dropped + told.copied, since.len() as u64, "{told:?}");
            let now = everything(&mapping, SIZE);
            assert_eq!(others(&then, &now), Vec::<usize>::new(), "{revert:?}");
            for index in 0..SIZE {
                assert_eq!(
                    again.read(index),
                    then[(index * PAGE) as usize],
                    "the other mapping reads page {index} as it was"
                );
            }
        }
        let held = pages(&control.holds(&region.chain.own).unwrap().unwrap())
            .iter()
            .map(|run| run.1)
            .sum::<u64>();
        assert_eq!(
            held,
            match revert {
                Revert::Drop => 0,
                Revert::Copy => since.len() as u64,
            },
            "a page dropped leaves the own layer, one copied over stays in it"
        );
        assert_eq!(
            reverted(&mapping, Revert::Drop).dropped,
            held,
            "a drop takes what a copy left"
        );
        assert_eq!(reverted(&mapping, revert), Reverted::default());
        unmap(again, &mapping);
        removed(&control, vec![(region, mapping)]);
        forgotten(&control, [&frozen]);
        base.forgotten(&control);
    }
    println!(
        "virtax-try: a reverted memory was byte for byte what its latest freeze held, dropping and copying"
    );
}

/// Copied over, a page stays where it is mapped and writing it faults no
/// more; dropped, each first write faults.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_copied_over_is_written_again_without_a_fault_and_is_told_written() {
    const SIZE: u64 = 256;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("revert-kept-{run}"));
    for index in 0..SIZE {
        mapping.write(index, 0x11);
    }
    let region = freeze(&control, &region);
    let frozen = frozen_layer(&region);
    let mut faults = BTreeMap::new();
    for revert in BOTH {
        for index in 0..SIZE {
            mapping.write(index, 0x22);
        }
        reverted(&mapping, revert);
        let _ = control.written(&region.name, Bytes(SIZE * PAGE));
        for index in 0..SIZE {
            mapping.write(index, 0x33);
        }
        let told = reverted(&mapping, revert);
        assert_eq!(told.dropped + told.copied, SIZE);
        assert_eq!(
            pages(
                &control
                    .written(&region.name, Bytes(SIZE * PAGE))
                    .expect("the module tells the written pages")
                    .expect("the region is there")
            ),
            vec![(0, SIZE)],
            "what a revert changed is told written"
        );
        for index in 0..SIZE {
            mapping.write(index, 0x44);
        }
        reverted(&mapping, revert);
        let before = minor_faults();
        for index in 0..SIZE {
            mapping.write(index, 0x55);
        }
        faults.insert(format!("{revert:?}"), minor_faults() - before);
        reverted(&mapping, revert);
        assert!((0..SIZE).all(|index| mapping.page(index)[100] == 0x11));
    }
    println!("virtax-try: faults writing {SIZE} pages again after a revert: {faults:?}");
    assert!(faults["Drop"] >= SIZE as i64);
    assert!(faults["Copy"] < 8, "{faults:?}");
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&frozen]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_revert_of_a_layer_that_is_not_the_own_one_is_refused_and_of_one_region_leaves_the_others() {
    const SIZE: u64 = 128;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let name = memory(&format!("revert-named-{run}"));
    let made: Vec<_> = (0..2)
        .map(|at| {
            let region = control
                .create(Bytes(SIZE * PAGE), &[], &own())
                .expect("the module makes a region")
                .expect("the module makes a region");
            control
                .map(&region.name, &name, Bytes(at * SIZE * PAGE))
                .expect("the module maps it")
                .expect("the module maps it");
            region
        })
        .collect();
    let mapping = Mapping::of(
        Memory::take(&name)
            .expect("the memory is there")
            .expect("the memory is there"),
    );
    for index in 0..2 * SIZE {
        mapping.write(index, 0x11);
    }
    let was = made[0].chain.own.clone();
    let made: Vec<_> = made.iter().map(|region| freeze(&control, region)).collect();
    for index in 0..2 * SIZE {
        mapping.write(index, 0x22);
    }
    for revert in BOTH {
        for wrong in [&was, &layer("revert-no-such")] {
            let refused = mapping
                .memory
                .revert(Some(wrong), revert)
                .expect("the module answers");
            assert!(
                matches!(&refused, Err(RevertFailure::NoSuchLayer(none)) if none.layer == *wrong),
                "{refused:?}"
            );
        }
        assert!((0..2 * SIZE).all(|index| mapping.page(index)[100] == 0x22));
    }
    let told = mapping
        .memory
        .revert(Some(&made[1].chain.own), Revert::Drop)
        .expect("the module reverts")
        .expect("the layer is a region's own");
    assert_eq!(told.dropped, SIZE);
    assert!((0..SIZE).all(|index| mapping.page(index)[100] == 0x22));
    assert!((SIZE..2 * SIZE).all(|index| mapping.page(index)[100] == 0x11));
    assert_eq!(reverted(&mapping, Revert::Drop).dropped, SIZE);
    assert!((0..2 * SIZE).all(|index| mapping.page(index)[100] == 0x11));
    println!("virtax-try: a revert goes by the own layer's name, and refuses any other");
    drop(mapping);
    let frozen: Vec<_> = made.iter().map(frozen_layer).collect();
    for region in &made {
        control
            .remove(&region.name)
            .expect("the module removes it")
            .expect("the module removes it");
    }
    forgotten(&control, &frozen);
}

/// The own layer's pages put away are given up with their slots, and a page
/// below that is put away is brought back by the next access: a revert reads
/// nothing back.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_revert_of_pages_put_away_gives_their_slots_back_and_reads_as_the_freeze() {
    const SIZE: u64 = 24 * MIB / PAGE;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let file = crate::away::File::made("revert", 256 * MIB);
    for revert in BOTH {
        let (region, mapping) = mapped(&control, SIZE, &[], &format!("revert-away-{run}"));
        for index in 0..SIZE {
            mapping.write(index, (index % 251) as u8 + 1);
        }
        let region = freeze(&control, &region);
        let frozen = frozen_layer(&region);
        for index in 0..SIZE {
            mapping.write(index, 0);
        }
        let away = crate::away::put_away(&control, &file, 8 * MIB);
        let until = Instant::now() + Duration::from_secs(10);
        let held = loop {
            let held = control.held().expect("the module says what it holds");
            if held.in_memory.0 <= 8 * MIB || Instant::now() > until {
                break held;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(held.in_memory.0 <= 8 * MIB, "{held:?}");
        let told = reverted(&mapping, revert);
        assert_eq!(told.dropped + told.copied, SIZE, "{told:?}");
        let after = control.held().expect("the module says what it holds");
        assert!(
            after.in_memory.0 + after.put_away.0 <= (SIZE + told.copied) * PAGE,
            "what is left is the frozen layer and what was copied over: {after:?}, {told:?}"
        );
        assert_eq!(
            (0..SIZE)
                .filter(|&index| mapping.page(index)[100] != (index % 251) as u8 + 1)
                .count(),
            0
        );
        println!(
            "virtax-try: {revert:?} with {} of {} MiB put away: {told:?}",
            held.put_away.0 / MIB,
            2 * SIZE * PAGE / MIB
        );
        removed(&control, vec![(region, mapping)]);
        forgotten(&control, [&frozen]);
        drop(away);
    }
}

/// A page laid as zeros is the one page of zeros every layer shares. In the
/// own layer it is given up and never copied over, which would write what
/// every other layer reads; in the layer below it is what a page goes back to.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_revert_never_writes_the_page_of_zeros_that_layers_share() {
    const SIZE: u64 = 256;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    for revert in BOTH {
        let (base, mapping) = mapped(&control, SIZE, &[], &format!("revert-zeros-below-{run}"));
        for index in 0..SIZE {
            mapping.write(index, 0x11);
        }
        let base = freeze(&control, &base);
        let below = frozen_layer(&base);
        removed(&control, vec![(base, mapping)]);

        let region = control
            .create(Bytes(SIZE * PAGE), std::slice::from_ref(&below), &own())
            .expect("the module answers create")
            .expect("the region is made");
        let name = memory(&format!("revert-zeros-{run}"));
        control
            .map(&region.name, &name, Bytes(0))
            .expect("the module answers map")
            .expect("the region is mapped");
        // Every other page is zeros in the own layer.
        for index in (0..SIZE).step_by(2) {
            let page = virtax_host_module::Pages {
                from: Bytes(index * PAGE),
                size: Bytes(PAGE),
            };
            control
                .write_zeros(&region.name, page)
                .expect("the module answers write")
                .expect("the zeros are laid");
        }
        let taken = Memory::take(&name).expect("the module answers take");
        let mapping = Mapping::of(taken.expect("the memory is there"));
        let is = |even: u8| {
            (0..SIZE).all(|index| {
                mapping.page(index)[100] == if index.is_multiple_of(2) { even } else { 0x11 }
            })
        };
        assert!(is(0), "the zeros are over the layer below");

        // Under the freeze: what is written goes back to the zeros.
        let region = freeze(&control, &region);
        let zeros = frozen_layer(&region);
        for index in 0..SIZE {
            mapping.write(index, 0x22);
        }
        let told = reverted(&mapping, revert);
        assert_eq!(told.dropped + told.copied, SIZE);
        assert!(is(0), "{revert:?} goes back to the zeros laid");
        removed(&control, vec![(region, mapping)]);
        forgotten(&control, [&zeros]);

        // In the own layer: they are given up, and stay zeros for others.
        let region = control
            .create(Bytes(SIZE * PAGE), std::slice::from_ref(&below), &own())
            .expect("the module answers create")
            .expect("the region is made");
        control
            .map(&region.name, &name, Bytes(0))
            .expect("the module answers map")
            .expect("the region is mapped");
        let all = virtax_host_module::Pages {
            from: Bytes(0),
            size: Bytes(SIZE * PAGE),
        };
        control
            .write_zeros(&region.name, all)
            .expect("the module answers write")
            .expect("the zeros are laid");
        let taken = Memory::take(&name).expect("the module answers take");
        let mapping = Mapping::of(taken.expect("the memory is there"));
        assert!((0..SIZE).all(|index| mapping.page(index)[100] == 0));
        let told = reverted(&mapping, revert);
        assert_eq!((told.dropped, told.copied), (SIZE, 0));
        assert!((0..SIZE).all(|index| mapping.page(index)[100] == 0x11));
        let (other, fresh) = mapped(&control, 1, &[], &format!("revert-zeros-other-{run}"));
        assert!(
            fresh.page(0).iter().all(|byte| *byte == 0),
            "the page of zeros is still zeros"
        );
        removed(&control, vec![(region, mapping), (other, fresh)]);
        forgotten(&control, [&below]);
    }
}

/// Faults, reverts, written() rounds and evictions at once on one memory,
/// with every page read being one some moment had; at rest, one more revert
/// leaves the freeze.
#[test]
#[ignore = "needs root and the host module loaded"]
fn reverts_under_writing_threads_leave_the_freeze_once_they_stop() {
    const SIZE: u64 = 8 * MIB / PAGE;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let file = crate::away::File::made("revert-race", 256 * MIB);
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("revert-race-{run}"));
    for index in 0..SIZE {
        mapping.write(index, 0x11);
    }
    let region = freeze(&control, &region);
    let frozen = frozen_layer(&region);
    let away = crate::away::put_away(&control, &file, 12 * MIB);
    let stop = AtomicBool::new(false);
    let address = mapping.address();
    let reverts = std::thread::scope(|scope| {
        for thread in 0..3u64 {
            let (stop, address) = (&stop, &address);
            scope.spawn(move || {
                let mut at = thread * 977;
                while !stop.load(Ordering::Relaxed) {
                    at = (at * 25 + 13 + thread) % SIZE;
                    address.write(at, 0x22);
                    // SAFETY: byte 100 of a page of the live mapping, where every write goes.
                    let read = unsafe {
                        address
                            .0
                            .add(usize::try_from(at * PAGE).expect("it is small") + 100)
                            .read_volatile()
                    };
                    assert!(read == 0x11 || read == 0x22, "{read:#x}");
                }
            });
        }
        let telling = &stop;
        let (control, name) = (&control, &region.name);
        scope.spawn(move || {
            while !telling.load(Ordering::Relaxed) {
                control
                    .written(name, Bytes(SIZE * PAGE))
                    .expect("the module tells the written pages")
                    .expect("the region is there");
            }
        });
        let until = Instant::now() + Duration::from_secs(4);
        let mut reverts = 0u64;
        while Instant::now() < until {
            for revert in BOTH {
                reverted(&mapping, revert);
                reverts += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        reverts
    });
    reverted(&mapping, Revert::Copy);
    assert!((0..SIZE).all(|index| mapping.page(index)[100] == 0x11));
    reverted(&mapping, Revert::Drop);
    assert!((0..SIZE).all(|index| mapping.page(index)[100] == 0x11));
    println!("virtax-try: {reverts} reverts under three writing threads left the freeze");
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&frozen]);
    drop(away);
}

/// A freeze that comes into a revert keeps what is left of the layer for the
/// point it makes, and the revert says it was overtaken.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_revert_a_freeze_comes_into_says_so_and_leaves_the_new_layer_alone() {
    crate::away::test_hooks();
    const SIZE: u64 = 512;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    for revert in BOTH {
        let (region, mapping) = mapped(&control, SIZE, &[], &format!("revert-overtaken-{run}"));
        for index in 0..SIZE {
            mapping.write(index, 0x11);
        }
        let region = freeze(&control, &region);
        let first = frozen_layer(&region);
        for index in 0..SIZE {
            mapping.write(index, 0x22);
        }
        let hook = crate::away::hook("hold_reverted");
        std::fs::write(&hook, "1\n").expect("the module holds the next revert");
        let (answer, held, region) = std::thread::scope(|scope| {
            let reverting = scope.spawn(|| mapping.memory.revert(None, revert));
            let held = held_within("hold_reverted", Duration::from_secs(10));
            let region = freeze(&control, &region);
            mapping.write(SIZE - 1, 0x33);
            std::fs::write(&hook, "0\n").expect("the module lets its hook go");
            (reverting.join().expect("the revert ends"), held, region)
        });
        assert!(held, "the revert was held after its first group");
        assert_eq!(
            answer.expect("the module answers"),
            Err(RevertFailure::FrozenSince(FrozenSince))
        );
        assert_eq!(mapping.page(0)[100], 0x11, "the first group was undone");
        assert_eq!(mapping.page(SIZE - 2)[100], 0x22, "the rest was not");
        assert_eq!(
            mapping.page(SIZE - 1)[100],
            0x33,
            "what was written since the new freeze stays"
        );
        let second = frozen_layer(&region);
        removed(&control, vec![(region, mapping)]);
        forgotten(&control, [&first, &second]);
    }
}

fn median(mut took: Vec<Duration>) -> Duration {
    took.sort();
    took[took.len() / 2]
}

/// What a revert costs by the pages written since the freeze, and what the
/// same undoing costs by a release of the whole memory; and writing the pages
/// again, which a dropped page pays for with a fault.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_revert_is_timed_by_the_pages_written() {
    const SIZE: u64 = (1 << 30) / PAGE;
    let run = std::process::id();
    let control = crate::common::open().expect("the host module is loaded");
    let (region, mapping) = mapped(&control, SIZE, &[], &format!("revert-timed-{run}"));
    for index in 0..SIZE {
        mapping.write(index, 0x11);
    }
    let region = freeze(&control, &region);
    let frozen = frozen_layer(&region);
    for (how, step) in [("scattered", 1), ("in runs of 16", 16)] {
        for written in [0u64, 100, 1000, 10_000, 100_000] {
            let rounds = if written > 10_000 { 3 } else { 9 };
            let at =
                |which: u64| (which / step * (SIZE / (written / step + 1)) + which % step) % SIZE;
            let write = || {
                let began = Instant::now();
                for which in 0..written {
                    mapping.write(at(which), 0x22);
                }
                began.elapsed()
            };
            let mut said = format!("virtax-try: {written} pages of 1 GiB written {how}:");
            for (name, revert) in [
                ("released whole", None),
                ("dropped", Some(Revert::Drop)),
                ("copied", Some(Revert::Copy)),
            ] {
                let mut undone = Vec::new();
                let mut wrote = Vec::new();
                for _ in 0..rounds {
                    wrote.push(write());
                    let began = Instant::now();
                    let count = match revert {
                        None => mapping
                            .memory
                            .release(0, SIZE)
                            .expect("the module releases"),
                        Some(revert) => {
                            let told = reverted(&mapping, revert);
                            told.dropped + told.copied
                        }
                    };
                    undone.push(began.elapsed());
                    assert_eq!(count, written);
                }
                said.push_str(&format!(
                    " {name} {:?} (written again in {:?})",
                    median(undone),
                    median(wrote)
                ));
            }
            reverted(&mapping, Revert::Drop);
            println!("{said}");
        }
    }
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&frozen]);
}
