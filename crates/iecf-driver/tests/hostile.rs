//! Text nobody wrote on purpose, and text larger than anybody writes.
//!
//! Every other test gives iecf a program that is well formed and small.
//! The checker runs in a browser as one types, and on a server against
//! whatever it is sent - so what it does with the rest is tested here:
//! it answers, with diagnostics or without, and it does not take a time
//! that grows with the square of the text.

use iecf_sema::Options;
use std::path::Path;
use std::time::{Duration, Instant};

fn cases() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harness/cases");
    let mut found: Vec<(String, String)> = std::fs::read_dir(dir)
        .expect("harness/cases")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "st"))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), std::fs::read_to_string(e.path()).unwrap()))
        .collect();
    found.sort();
    found
}

/// xorshift: the same mutations on every run, with no dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize
    }
}

const SPLICES: [&str; 24] = [
    "", ";", ":", ":=", "(", ")", "[", "]", "#", "1#0", "16#", "..", "END_VAR", "END_IF", "VAR", "IF", "THEN", "'",
    "\"", "(*", "*)", "%IX", "T#", "\u{FEFF}",
];

/// The harness's programs with a piece taken out, doubled, moved or
/// replaced - a few thousand of them. Each is checked, and built when it
/// checks: neither may panic. (A panic is the test's failure; a mutation
/// that still compiles is a program, and those are tested elsewhere.)
#[test]
fn a_mutated_program_is_answered() {
    let cases = cases();
    assert!(cases.len() > 100, "harness/cases is where the programs are");
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..1500 {
        let (name, text) = &cases[rng.next() % cases.len()];
        // Cut at characters, between tokens or inside them.
        let at: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        let (a, b) = (at[rng.next() % at.len()], at[rng.next() % at.len()]);
        let (a, b) = (a.min(b), a.max(b).min(a.min(b) + 40));
        let b = at[at.partition_point(|&i| i < b).min(at.len() - 1)];
        let mutated = match rng.next() % 4 {
            0 => format!("{}{}", &text[..a], &text[b..]),
            1 => format!("{}{}{}", &text[..b], &text[a..b], &text[b..]),
            2 => format!("{}{}{}", &text[..a], SPLICES[rng.next() % SPLICES.len()], &text[b..]),
            _ => format!("{}{}{}", &text[..a], SPLICES[rng.next() % SPLICES.len()], &text[a..]),
        };
        let files = [(name.clone(), mutated.clone())];
        let outcome = std::panic::catch_unwind(|| {
            let report = iecf_driver::check(files.clone(), &Options::default());
            if !report.has_errors() {
                let _ = iecf_driver::build(files.clone(), &Options::default());
            }
        });
        assert!(outcome.is_ok(), "round {round}: iecf panicked on a mutation of {name}:\n{mutated}");
    }
}

fn timed(text: String) -> Duration {
    let began = Instant::now();
    let report = iecf_driver::check([("large.st".to_string(), text)], &Options::default());
    assert!(!report.has_errors(), "{}", report.to_short());
    began.elapsed()
}

const CONFIGURATION: &str = "CONFIGURATION c RESOURCE r ON pc TASK t(INTERVAL := T#10ms); PROGRAM i WITH t : p; END_RESOURCE END_CONFIGURATION\n";

fn blocks(n: usize) -> String {
    let mut text = String::from(CONFIGURATION);
    for i in 0..n {
        text += &format!(
            "FUNCTION_BLOCK fb{i} VAR_INPUT a : INT; END_VAR VAR_OUTPUT q : INT; END_VAR q := a + {}; END_FUNCTION_BLOCK\n",
            i % 100
        );
    }
    text += "PROGRAM p VAR x : INT;\n";
    for i in 0..n {
        text += &format!(" i{i} : fb{i};\n");
    }
    text += "END_VAR\n";
    for i in 0..n {
        text += &format!(" i{i}(a := x); x := i{i}.q;\n");
    }
    text + "END_PROGRAM\n"
}

fn statements(n: usize) -> String {
    format!(
        "{CONFIGURATION}PROGRAM p VAR x : DINT; i : DINT; k : DINT; END_VAR\n{}END_PROGRAM\n",
        " x := x * k + i;\n".repeat(n)
    )
}

/// Twice the text is about twice the time. Two passes of the generator
/// were of the square of it until 2026-11-30: one read the whole C again
/// for each block (2,000 blocks: 28 s), one the whole POU again for each
/// assignment (8,000 statements: 5 s). Measured as a ratio, so a slow
/// machine and an unoptimised build pass as a fast one does - 4x the text
/// in under 10x the time, where the square of it is 16x.
#[test]
fn a_large_project_takes_time_in_proportion() {
    for (what, text) in [("blocks", blocks as fn(usize) -> String), ("statements", statements)] {
        let small = timed(text(250)).max(Duration::from_millis(5));
        let large = timed(text(1000));
        assert!(large < small * 10, "{what}: 250 took {small:?} and 1000 took {large:?} - more than in proportion");
    }
}
