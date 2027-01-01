//! The tables of the README, from the result files and nothing else: what
//! the README says between a pair of `<!-- NAME -->` marks is what this makes
//! of `rewind/results`, and a test here fails when it is not.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use serde_json::Value;

/// The rows of the curve that the README has; the file has them all.
const PAGES: [f64; 4] = [0.0, 1_000.0, 10_000.0, 100_000.0];
const GIB: [f64; 3] = [1.0, 4.0, 12.0];

/// How many batches of checked rewinds there are.
const BATCHES: usize = 10;

struct Results<'a>(&'a Path);

impl Results<'_> {
    fn read(&self, name: &str) -> Result<Value> {
        let at = self.0.join(name).with_extension("json");
        let text = std::fs::read_to_string(&at)
            .with_context(|| format!("cannot read {}", at.display()))?;
        serde_json::from_str(&text).with_context(|| format!("{} is no JSON", at.display()))
    }

    /// What a test's log says between `from` and `to` on the line that has
    /// both.
    fn logged(&self, name: &str, from: &str, to: &str) -> Result<String> {
        let at = self.0.join(name);
        let text = std::fs::read_to_string(&at)
            .with_context(|| format!("cannot read {}", at.display()))?;
        text.lines()
            .find_map(|line| line.strip_prefix(from)?.strip_suffix(to))
            .map(str::to_owned)
            .with_context(|| format!("{name} has no line of {from}...{to}"))
    }
}

fn number(of: &Value, at: &str) -> Result<f64> {
    of.pointer(at)
        .and_then(Value::as_f64)
        .with_context(|| format!("no number at {at}"))
}

/// Milliseconds or a rate as they are read: three figures, no more.
fn short(number: f64) -> String {
    match number {
        ..10.0 => format!("{number:.1}"),
        ..1000.0 => format!("{number:.0}"),
        _ => thousands(number),
    }
}

fn thousands(number: f64) -> String {
    let digits = format!("{number:.0}");
    let mut said = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            said.push(',');
        }
        said.push(digit);
    }
    said
}

fn median_and_p99(of: &Value, at: &str) -> Result<String> {
    median_and(of, at, "p99")
}

fn median_and_slowest(of: &Value, at: &str) -> Result<String> {
    median_and(of, at, "most")
}

fn median_and(of: &Value, at: &str, other: &str) -> Result<String> {
    Ok(format!(
        "{} / {}",
        short(number(of, &format!("{at}/median"))?),
        short(number(of, &format!("{at}/{other}"))?)
    ))
}

/// Each part of the README that is made here, by the name of its marks.
pub fn parts(results: &Path) -> Result<Vec<(&'static str, String)>> {
    let metal = &results.join("bare-metal");
    let (results, metal) = (Results(results), Results(metal));
    Ok(vec![
        ("headline", headline(&results, &metal)?),
        ("rates", rates(&results)?),
        ("by-pages", by_pages(&results)?),
        ("by-size", by_size(&results)?),
        ("by-disk", by_disk(&results)?),
        ("by-branch", by_branch(&results)?),
        ("search", search(&results)?),
        ("hunt", hunt(&results)?),
        ("checks", checks(&results)?),
        ("metal-rates", metal_rates(&metal)?),
        ("metal-turns", metal_turns(&metal)?),
        ("metal-rest", metal_rest(&metal)?),
    ])
}

fn headline(results: &Results, metal: &Results) -> Result<String> {
    let one = results.read("rates-1-at-once")?;
    let stock = results.read("rates-stock")?;
    let (metal_one, metal_stock) = (metal.read("rates-1-at-once")?, metal.read("rates-stock")?);
    let rewind = |rates: &serde_json::Value| number(rates, "/rewind/reset_ms/median");
    let start = |rates: &serde_json::Value| number(rates, "/start_from_a_point/reset_ms/median");
    Ok(format!(
        "**{} ms** to put a running machine back. virtax as released takes {} ms to make a new one from the same point. \
         On bare metal it was {} ms against {}, with the build of 29 December. With a command run after each reset, that is **{} resets a second** \
         against {}, or {} if removing the used machine isn't counted.\n",
        short(rewind(&one)?),
        short(start(&stock)?),
        short(rewind(&metal_one)?),
        short(start(&metal_stock)?),
        short(number(&one, "/rewind/per_second")?),
        short(number(&stock, "/start_from_a_point/per_second")?),
        short(number(
            &stock,
            "/start_from_a_point/per_second_were_removal_free"
        )?),
    ))
}

fn rates(results: &Results) -> Result<String> {
    let mut said = String::from(
        "| | Reset, median / p99 | Reset and work, median / p99 | Resets a second |\n|---|---|---|---|\n",
    );
    for (file, at_once) in [("rates-1-at-once", "one"), ("rates-4-at-once", "four")] {
        let rates = results.read(file)?;
        for (way, name) in [
            ("rewind", "Rewind"),
            ("start_from_a_point", "New machine from the point"),
        ] {
            writeln!(
                said,
                "| {name}, {at_once} at a time | {} ms | {} ms | {} |",
                median_and_p99(&rates, &format!("/{way}/reset_ms"))?,
                median_and_p99(&rates, &format!("/{way}/reset_and_work_ms"))?,
                short(number(&rates, &format!("/{way}/per_second"))?),
            )?;
        }
        writeln!(
            said,
            "| New machine, {at_once} at a time, not counting its removal | | | {} |",
            short(number(
                &rates,
                "/start_from_a_point/per_second_were_removal_free"
            )?),
        )?;
    }
    let stock = results.read("rates-stock")?;
    writeln!(
        said,
        "| New machine, one at a time, on virtax v0.1.25 as released | {} ms | {} ms | {} |",
        median_and_p99(&stock, "/start_from_a_point/reset_ms")?,
        median_and_p99(&stock, "/start_from_a_point/reset_and_work_ms")?,
        short(number(&stock, "/start_from_a_point/per_second")?),
    )?;
    Ok(said)
}

fn by_pages(results: &Results) -> Result<String> {
    let curve = results.read("curve")?;
    let mut said = String::from(
        "| Pages written by the command | Pages undone | Machine held still, median / slowest of 20 | Whole call, median / slowest of 20 |\n|---|---|---|---|\n",
    );
    for row in rows(&curve, "/by_pages_written_in_4_gib")? {
        if !PAGES.contains(&number(row, "/pages_asked")?) {
            continue;
        }
        writeln!(
            said,
            "| {} | {} | {} ms | {} ms |",
            thousands(number(row, "/pages_asked")?),
            thousands(number(row, "/pages_undone_median")?),
            median_and_slowest(row, "/held_still_ms")?,
            median_and_slowest(row, "/call_ms")?,
        )?;
    }
    Ok(said)
}

fn by_size(results: &Results) -> Result<String> {
    let curve = results.read("curve")?;
    let mut said = String::from(
        "| Machine's memory | Pages undone | Rewind, median / slowest of 20 | Rewind and a first command, median | New machine and a first command, median |\n|---|---|---|---|---|\n",
    );
    for row in rows(&curve, "/by_memory_size")? {
        if !GIB.contains(&number(row, "/gib")?) {
            continue;
        }
        writeln!(
            said,
            "| {} GiB | {} | {} ms | {} ms | {} ms |",
            number(row, "/gib")?,
            thousands(number(row, "/pages_undone_median")?),
            median_and_slowest(row, "/call_ms")?,
            short(number(row, "/until_first_exec_ms/median")?),
            short(number(
                row,
                "/start_from_a_point_until_first_exec_ms/median"
            )?),
        )?;
    }
    Ok(said)
}

fn by_disk(results: &Results) -> Result<String> {
    let disk = results.read("disk")?;
    let mut said = String::from(
        "| Written to a disk since the point | Whole call, median / slowest of 10 |\n|---|---|\n",
    );
    for row in rows(&disk, "/by_mib_written")? {
        writeln!(
            said,
            "| {} MiB | {} ms |",
            number(row, "/mib")?,
            median_and_slowest(row, "/call_ms")?,
        )?;
    }
    Ok(said)
}

/// From one branch to another, by what each of the two wrote.
fn by_branch(results: &Results) -> Result<String> {
    let branches = results.read("branches")?;
    let mut said = String::from(
        "| Each branch wrote | Pages that change | Whole call, median / slowest | Switch and a first command, median | New machine and a first command, median |\n|---|---|---|---|---|\n",
    );
    for row in rows(&branches, "/by_what_each_branch_wrote")? {
        let wrote = match (number(row, "/pages_each")?, number(row, "/disk_mib_each")?) {
            (0.0, 0.0) => "next to nothing".to_owned(),
            (pages, 0.0) => format!("{} pages of memory", thousands(pages)),
            (_, mib) => format!("{mib} MiB of disk"),
        };
        writeln!(
            said,
            "| {wrote} | {} | {} ms | {} ms | {} ms |",
            thousands(number(row, "/pages_changed_median")?),
            median_and_slowest(row, "/call_ms")?,
            short(number(row, "/until_first_exec_ms/median")?),
            short(number(row, "/new_machine_until_first_exec_ms/median")?),
        )?;
    }
    Ok(said)
}

/// The same search twice: the same steps from the same states.
fn search(results: &Results) -> Result<String> {
    let mut said = String::from(
        "| Each try begins with | Until the try is done, median / p99 | Until the capture answers, median | Tries a second | The whole search |\n|---|---|---|---|---|\n",
    );
    let mut asked = Vec::new();
    for (file, name) in [
        ("search-rewind", "a rewind to its state, in one machine"),
        ("search-fresh", "a new machine from its state"),
    ] {
        let search = results.read(file)?;
        ensure!(
            number(&search, "/states_looked_at_again_and_the_same")?
                == number(&search, "/steps")? + 1.0,
            "a state of the search was not looked at again"
        );
        asked.push(
            ["steps", "tries_of_each_step", "seed", "keys", "root"]
                .map(|asked| search[asked].clone()),
        );
        writeln!(
            said,
            "| {name} | {} ms | {} ms | {} | {} s |",
            median_and_p99(&search, "/until_a_try_is_done_ms")?,
            short(number(&search, "/until_a_capture_answers_ms/median")?),
            short(number(&search, "/tries_per_second")?),
            short(number(&search, "/seconds")?),
        )?;
    }
    ensure!(asked[0] == asked[1], "the two searches are not the same");
    Ok(said)
}

/// The hunt's story, both ways, from the same first seed.
fn hunt(results: &Results) -> Result<String> {
    let mut said = String::from(
        "| Each case starts from the loaded server by | Cases a second | First crash | Cut down to |\n|---|---|---|---|\n",
    );
    for (file, name) in [("hunt-rewind", "a rewind"), ("hunt-fresh", "a new machine")] {
        let hunt = results.read(file)?;
        ensure!(
            number(&hunt, "/seeds_from")? == 1.0,
            "the hunt's seeds were chosen"
        );
        let commands = rows(&hunt, "/found/commands")?;
        let commands: Vec<_> = commands.iter().filter_map(Value::as_str).collect();
        writeln!(
            said,
            "| {name} | {} | case {}, after {} s | `{}` |",
            short(number(&hunt, "/cases_per_second")?),
            thousands(number(&hunt, "/found/after_cases")?),
            short(number(&hunt, "/found/after_seconds")?),
            commands.join("`, `"),
        )?;
    }
    Ok(said)
}

fn rows<'a>(of: &'a Value, at: &str) -> Result<&'a Vec<Value>> {
    of.pointer(at)
        .and_then(Value::as_array)
        .with_context(|| format!("no rows at {at}"))
}

fn checks(results: &Results) -> Result<String> {
    let mut said = String::from("| Check | Result | File |\n|---|---|---|\n");
    let (mut rounds, mut clean) = (0.0, 0.0);
    for batch in 1..=BATCHES {
        let batch = results.read(&format!("clean-{batch:02}"))?;
        rounds += number(&batch, "/rounds")?;
        clean += number(&batch, "/clean")?;
    }
    writeln!(
        said,
        "| Rewinds checked from inside the machine | {} of {} clean | `clean-01.json` to `clean-{BATCHES:02}.json` |",
        thousands(clean),
        thousands(rounds),
    )?;
    let soak = results.read("soak")?;
    ensure!(
        soak["module_before"] == soak["module_after"],
        "the host module holds other than it did before the soak"
    );
    writeln!(
        said,
        "| {} minutes with network load, captures and forks beside it | {} of {} clean, the module holds what it held before; the call took {} ms at the median, {} ms at p99, {} ms at most, and the machine was held still for {} ms at most | `soak.json` |",
        short(number(&soak, "/seconds")? / 60.0),
        thousands(number(&soak, "/clean")?),
        thousands(number(&soak, "/rewinds")?),
        short(number(&soak, "/times/call_ms/median")?),
        short(number(&soak, "/times/call_ms/p99")?),
        short(number(&soak, "/times/call_ms/most")?),
        short(number(&soak, "/times/held_still_ms/most")?),
    )?;
    let disk = results.read("disk")?;
    writeln!(
        said,
        "| Two disks written at random, put back, and every file read from them again | {} of {} the same, and {} machines started from points taken after | `disk.json` |",
        number(&disk, "/clean")?,
        number(&disk, "/rounds")?,
        number(&disk, "/forks_checked")?,
    )?;
    ensure!(
        rows(&disk, "/failed")?.is_empty(),
        "a disk was not put back"
    );
    let tree = results.read("tree")?;
    ensure!(rows(&tree, "/failed")?.is_empty(), "a switch went wrong");
    writeln!(
        said,
        "| {} machines sent to any of {} points of one tree, each looked over after every switch | {} of {} whole, {} of them to a point of another machine; {} hibernated and woken after | `tree.json` |",
        number(&tree, "/machines")?,
        number(&tree, "/points")?,
        number(&tree, "/whole")?,
        number(&tree, "/switches")?,
        number(&tree, "/to_another_machines_ms/of")?,
        number(&tree, "/hibernated_and_woken_after")?,
    )?;
    let kills = results.read("kills")?;
    ensure!(
        rows(&kills, "/failed")?.is_empty(),
        "a killed rewind left a machine half undone"
    );
    writeln!(
        said,
        "| The worker, the storage server, the monitor, or two of them, killed at a random moment during a rewind or just after it | {} of {} whole: either as it was, back at the point or started again from its disks, never a mix | `kills.json` |",
        number(&kills, "/whole")?,
        number(&kills, "/rounds")?,
    )?;
    let after = results.read("after")?;
    writeln!(
        said,
        "| A machine already put back: its open TCP connection answers, it is forked, it hibernates and wakes | {}, {} and {} times | `after.json` |",
        number(&after, "/answers_on_one_connection_open_at_the_point")?,
        number(&after, "/forks_of_a_machine_put_back")?,
        number(&after, "/hibernated_and_woken_after_a_rewind")?,
    )?;
    let moves = results.read("moves")?;
    writeln!(
        said,
        "| A machine put back and then moved to another worker; on that worker, rewinds to points from before the move and to a new one | {} of {} moves whole; {} and {} rewinds after them, all whole | `moves.json` |",
        number(&moves, "/moved_after_a_rewind_and_whole")?,
        number(&moves, "/rounds")?,
        number(&moves, "/put_back_to_the_point_it_moved_from")?
            + number(&moves, "/gone_to_a_point_left_on_the_other_worker")?,
        number(&moves, "/put_back_again_where_it_went")?,
    )?;
    writeln!(
        said,
        "| Every byte of memory, every register and every queue compared with the point | {} by copying, {} by dropping pages | `state-copy.txt`, `state-drop.txt` |",
        results.logged("state-copy.txt", "virtax-try: ", " restores clean")?,
        results.logged("state-drop.txt", "virtax-try: ", " restores clean")?,
    )?;
    let planted = ["Page", "Register", "Queue"].map(|undone| {
        let at = format!("virtax-try: left undone, {undone}: found ");
        results.logged("planted.txt", &at, "")
    });
    let [page, register, queue] = planted;
    writeln!(
        said,
        "| The same comparison with one page, one register or one queue left as it was on purpose | found {}, {} and {} | `planted.txt` |",
        page?, register?, queue?,
    )?;
    let wrong = results.logged(
        "translations-1.txt",
        "virtax-try: wrong reads in 1000 rewinds each of 1 processors, by what was left undone: ",
        "",
    )?;
    let wrong: Value = serde_json::from_str(&wrong).context("the wrong reads are no JSON")?;
    writeln!(
        said,
        "| Reads through page tables of the time given up, in 1,000 rewinds of a machine with one processor | {}, and {} without the fix described above | `translations-1.txt` |",
        number(&wrong, "/Nothing")?,
        number(&wrong, "/Translations")?,
    )?;
    let refusals = results.read("refusals")?;
    writeln!(
        said,
        "| Reasons to refuse, each brought about on purpose | {} of {} refused | `refusals.json` |",
        number(&refusals, "/refused")?,
        number(&refusals, "/of")?,
    )?;
    Ok(said)
}

/// The rates on the bare-metal server, with a row for new machines where my
/// build is installed and nothing is rewound beside them.
fn metal_rates(results: &Results) -> Result<String> {
    let mut said = rates(results)?;
    let alone = results.read("rates-alone")?;
    writeln!(
        said,
        "| New machine, one at a time, with my build installed and no rewinds beside it | {} ms | {} ms | {} |",
        median_and_p99(&alone, "/start_from_a_point/reset_ms")?,
        median_and_p99(&alone, "/start_from_a_point/reset_and_work_ms")?,
        short(number(&alone, "/start_from_a_point/per_second")?),
    )?;
    Ok(said)
}

/// New machines on the bare-metal server, the released virtax and my build
/// installed in turns, in the order they ran.
fn metal_turns(results: &Results) -> Result<String> {
    let mut said = String::from(
        "| New machines, one at a time, in the order they ran | Reset, median / p99 | Reset and work, median / p99 | Resets a second |\n|---|---|---|---|\n",
    );
    for turn in 1..=2 {
        for (file, name) in [
            ("stock", "virtax v0.1.25 as released"),
            ("mine", "my build"),
        ] {
            let rates = results.read(&format!("turn-{turn}-{file}"))?;
            writeln!(
                said,
                "| {name} | {} ms | {} ms | {} |",
                median_and_p99(&rates, "/start_from_a_point/reset_ms")?,
                median_and_p99(&rates, "/start_from_a_point/reset_and_work_ms")?,
                short(number(&rates, "/start_from_a_point/per_second")?),
            )?;
        }
    }
    Ok(said)
}

/// What else was measured on the bare-metal server, the slowest of each too.
fn metal_rest(results: &Results) -> Result<String> {
    let mut said = String::from("| | Result |\n|---|---|\n");
    let (mut rounds, mut clean) = (0.0, 0.0);
    for batch in 1..=BATCHES {
        let batch = results.read(&format!("clean-{batch:02}"))?;
        rounds += number(&batch, "/rounds")?;
        clean += number(&batch, "/clean")?;
    }
    writeln!(
        said,
        "| Rewinds checked from inside the machine | {} of {} clean |",
        thousands(clean),
        thousands(rounds),
    )?;
    let soak = results.read("soak")?;
    ensure!(
        soak["module_before"] == soak["module_after"],
        "the host module holds other than it did before the soak"
    );
    writeln!(
        said,
        "| {} minutes with network load, captures and forks beside it | {} of {} clean; the call took {} ms at the median, {} ms at p99, {} ms at most, and the machine was held still for {} ms at most |",
        short(number(&soak, "/seconds")? / 60.0),
        thousands(number(&soak, "/clean")?),
        thousands(number(&soak, "/rewinds")?),
        short(number(&soak, "/times/call_ms/median")?),
        short(number(&soak, "/times/call_ms/p99")?),
        short(number(&soak, "/times/call_ms/most")?),
        short(number(&soak, "/times/held_still_ms/most")?),
    )?;
    let kills = results.read("kills")?;
    let disk = results.read("disk")?;
    let tree = results.read("tree")?;
    for (of, wrong) in [
        (&kills, "a killed rewind left a machine half undone"),
        (&disk, "a disk was not put back"),
        (&tree, "a switch went wrong"),
    ] {
        ensure!(rows(of, "/failed")?.is_empty(), wrong);
    }
    writeln!(
        said,
        "| Rewinds with a process of virtax killed in them | {} of {} whole |",
        number(&kills, "/whole")?,
        number(&kills, "/rounds")?,
    )?;
    writeln!(
        said,
        "| Two disks written at random and put back | {} of {} the same |",
        number(&disk, "/clean")?,
        number(&disk, "/rounds")?,
    )?;
    writeln!(
        said,
        "| Switches between {} points of one tree | {} of {} whole; to a point of another machine {} ms, median / slowest |",
        number(&tree, "/points")?,
        number(&tree, "/whole")?,
        number(&tree, "/switches")?,
        median_and_slowest(&tree, "/to_another_machines_ms")?,
    )?;
    let branches = results.read("branches")?;
    for branch in rows(&branches, "/by_what_each_branch_wrote")? {
        let mib = number(branch, "/disk_mib_each")?;
        let pages = number(branch, "/pages_each")?;
        if mib < 64.0 && (mib > 0.0 || (pages > 0.0 && pages < 50_000.0)) {
            continue;
        }
        writeln!(
            said,
            "| A switch between branches that each wrote {} | {} ms, median / slowest; held still for {} ms at most; with a first command {} ms at the median, and a new machine with one {} ms |",
            match (mib > 0.0, pages > 0.0) {
                (true, _) => format!("{mib} MiB of disk"),
                (false, true) => "50,000 pages of memory".into(),
                (false, false) => "next to nothing".into(),
            },
            median_and_slowest(branch, "/call_ms")?,
            short(number(branch, "/held_still_ms/most")?),
            short(number(branch, "/until_first_exec_ms/median")?),
            short(number(branch, "/new_machine_until_first_exec_ms/median")?),
        )?;
    }
    for undone in rows(&disk, "/by_mib_written")? {
        let mib = number(undone, "/mib")?;
        if mib == 64.0 || mib == 1000.0 {
            writeln!(
                said,
                "| A rewind that undoes {mib} MiB of disk | {} ms, median / slowest of {} |",
                median_and_slowest(undone, "/call_ms")?,
                number(undone, "/call_ms/of")?,
            )?;
        }
    }
    writeln!(
        said,
        "| The search | {} s with rewinds, {} s with new machines |",
        short(number(&results.read("search-rewind")?, "/seconds")?),
        short(number(&results.read("search-fresh")?, "/seconds")?),
    )?;
    let (found, fresh) = (results.read("hunt-rewind")?, results.read("hunt-fresh")?);
    ensure!(
        fresh["found"].is_null(),
        "the hunt with new machines found the crash, and the README says it did not"
    );
    writeln!(
        said,
        "| The hunt | the crash after {} s with rewinds; with new machines {} cases in two minutes, too few to reach it |",
        short(number(&found, "/found/after_seconds")?),
        number(&fresh, "/cases")?,
    )?;
    Ok(said)
}

/// The bytes of `text` between a pair of marks.
fn between(text: &str, name: &str) -> Option<std::ops::Range<usize>> {
    let open = format!("<!-- {name} -->\n");
    let from = text.find(&open)? + open.len();
    let length = text[from..].find(&format!("<!-- /{name} -->"))?;
    Some(from..from + length)
}

/// Puts each part in the README, between its marks.
pub fn write(results: &Path, readme: &Path) -> Result<()> {
    let mut text = std::fs::read_to_string(readme)
        .with_context(|| format!("cannot read {}", readme.display()))?;
    for (name, part) in parts(results)? {
        let at = between(&text, name).with_context(|| format!("no marks named {name}"))?;
        text.replace_range(at, &part);
    }
    std::fs::write(readme, text).with_context(|| format!("cannot write {}", readme.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_said_in_three_figures() {
        assert_eq!(short(8.216), "8.2");
        assert_eq!(short(74.455), "74");
        assert_eq!(thousands(999.6), "1,000");
        assert_eq!(thousands(100_000.0), "100,000");
        assert_eq!(thousands(1_234_567.0), "1,234,567");
    }

    #[test]
    fn the_readme_says_what_the_result_files_say() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let readme = std::fs::read_to_string(here.join("../../README.md")).expect("the README");
        for (name, part) in parts(&here.join("../results")).expect("the results") {
            let said = between(&readme, name)
                .unwrap_or_else(|| panic!("the README has no part between the marks {name}"));
            assert_eq!(&readme[said], part, "the README's part {name}");
        }
    }
}
