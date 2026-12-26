//! The Lean model and the Rust node are one format, and this is the test that
//! says so.
//!
//! `kant-p2p-lean/KantP2P/Wire.lean` states the properties of the envelope and
//! the chat line; `kant-p2p/src/wire.rs` is the code that runs. The two are
//! transcriptions of the same JavaScript original, so the only way to keep them
//! the same format is to feed both the same corpus and compare what comes out.
//!
//! The corpus is `testdata/conformance.tsv`, shared with the Lean runner
//! (`kant-p2p-lean/Main.lean`, `KantP2P/Conformance.lean`). If this test fails,
//! one of the two implementations has drifted — do not "fix" it by editing the
//! corpus to match.

use std::path::{Path, PathBuf};
use std::process::Command;

use kant_p2p::wire::{self, Msg};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn corpus_path() -> PathBuf {
    manifest_dir().join("testdata").join("conformance.tsv")
}

fn lean_project() -> PathBuf {
    manifest_dir()
        .parent()
        .expect("kant-p2p has a parent directory")
        .join("kant-p2p-lean")
}

/// Run the Lean half of the check. The model is interpreted rather than
/// compiled into a native binary: a native exe would link leanp2p's C shims
/// (libsecp256k1, OpenSSL), which are not vendored here, and none of them are
/// on the path this check exercises.
fn lean_output(corpus: &Path) -> String {
    let project = lean_project();
    assert!(
        project.join("Main.lean").exists(),
        "expected the Lean model at {}",
        project.display()
    );
    // Build first: `lean --run` interprets imports from the build directory, so
    // without this the check would happily compare the Rust node against a stale
    // `.olean` of an older model.
    let build = Command::new("lake")
        .args(["build", "KantP2P.Conformance"])
        .current_dir(&project)
        .output()
        .expect("`lake` must be on PATH to check the Lean model against the Rust node");
    assert!(
        build.status.success(),
        "the Lean model does not build:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let out = Command::new("lake")
        .args(["env", "lean", "--run", "Main.lean"])
        .arg(corpus)
        .current_dir(&project)
        .output()
        .expect("`lake` must be on PATH to check the Lean model against the Rust node");
    assert!(
        out.status.success(),
        "the Lean conformance runner failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("the Lean runner prints UTF-8")
}

/// One line of the corpus, run through `wire.rs` and rendered exactly as
/// `KantP2P.Conformance.runRecord` renders it.
fn rust_line(record: &str) -> String {
    let fields: Vec<&str> = record.split('\t').collect();
    match fields.as_slice() {
        ["msg", room, sender, seq, body] => {
            match (
                wire::hex_decode(room),
                wire::hex_decode(sender),
                wire::hex_decode(seq),
                wire::hex_decode(body),
            ) {
                (Some(room), Some(sender), Some(seq), Some(body)) => {
                    // A sequence wider than `u64` is refused, not truncated.
                    match wire::nat_from_be(&seq) {
                        Some(seq) => Msg::new(
                            wire::ascii_chars(&room),
                            wire::ascii_chars(&sender),
                            seq,
                            body,
                        )
                        .print(),
                        None => "error".to_string(),
                    }
                }
                _ => "error".to_string(),
            }
        }
        ["parse", line] => match Msg::parse(line) {
            Ok(m) => format!(
                "ok\t{}\t{}\t{}\t{}",
                wire::hex_encode(&wire::ascii_bytes(&m.room)),
                wire::hex_encode(&wire::ascii_bytes(&m.sender)),
                wire::hex_encode(&wire::nat_be(m.seq)),
                wire::hex_encode(&m.body),
            ),
            Err(_) => "none".to_string(),
        },
        _ => "skip".to_string(),
    }
}

fn records(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

#[test]
fn the_lean_model_and_the_rust_node_agree_line_for_line() {
    let corpus = std::fs::read_to_string(corpus_path()).expect("the shared corpus is in the tree");
    let records = records(&corpus);
    assert!(records.len() >= 10, "the corpus has gone missing records");

    let rust: Vec<String> = records.iter().map(|r| rust_line(r)).collect();
    assert!(
        !rust.iter().any(|l| l == "skip"),
        "a corpus record is malformed, so it was not checked"
    );

    let lean = lean_output(&corpus_path());
    let lean: Vec<&str> = lean.lines().collect();
    assert_eq!(
        lean.len(),
        rust.len(),
        "the Lean runner produced {} lines for {} records",
        lean.len(),
        rust.len()
    );

    let mut mismatches = Vec::new();
    for (i, (record, (r, l))) in records.iter().zip(rust.iter().zip(lean.iter())).enumerate() {
        if r != l {
            mismatches.push(format!(
                "record {}: {}\n  rust: {}\n  lean: {}",
                i + 1,
                record,
                r,
                l
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "the two implementations of the wire format disagree:\n{}",
        mismatches.join("\n")
    );
}

/// The corpus is only worth running if it exercises both outcomes: some lines
/// must be accepted and some refused, or the agreement above is vacuous.
#[test]
fn the_corpus_covers_acceptance_and_refusal() {
    let corpus = std::fs::read_to_string(corpus_path()).expect("the shared corpus is in the tree");
    let rendered: Vec<String> = records(&corpus).iter().map(|r| rust_line(r)).collect();
    assert!(rendered.iter().any(|l| l.starts_with("ok\t")), "no line is accepted");
    assert!(rendered.iter().any(|l| l == "none"), "no line is refused");
    assert!(rendered.iter().any(|l| l == "error"), "no sequence is out of range");
}
