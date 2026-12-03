use std::env;

/// The only client/cache revision this engine builds.
#[rustfmt::skip]
pub const REVS: &[&str] = &["377"];

/// Revision gates the classic codebase uses. Milestone 1 replaces the
/// borrowed 289 protocol tables with 377 ones; until then these flags let the
/// classic 289-based engine compile while 530/647/742 code stays excluded.
const SINCE: &[&str] = &["244", "245_2", "254", "274", "289", "377"];
const BEFORE: &[&str] = &["530", "647", "742"];

/// Every historical revision name accepted by `cfg(rev = "...")` checks.
/// Only [`REVS`] is buildable; the other values exist so the inactive
/// protocol arms stay warning-free while Milestone 1 is in progress.
const KNOWN_REVS: &[&str] = &[
    "225", "244", "245.2", "254", "274", "289", "377", "530", "647", "742",
];

/// Every historical gate name, declared so inactive arms do not trip
/// `unexpected_cfgs`.
const KNOWN: &[&str] = &[
    "244", "245_2", "254", "274", "289", "377", "530", "647", "742",
];

pub fn compile_target_revision() {
    assert!(!REVS.is_empty(), "REVS must list at least one revision");
    println!("cargo::rerun-if-env-changed=REV");

    let values = KNOWN_REVS
        .iter()
        .map(|r| format!("\"{r}\""))
        .collect::<Vec<_>>()
        .join(", ");
    println!("cargo::rustc-check-cfg=cfg(rev, values({values}))");
    for id in KNOWN {
        println!("cargo::rustc-check-cfg=cfg(since_{id})");
        println!("cargo::rustc-check-cfg=cfg(before_{id})");
    }

    let active = match env::var("REV") {
        Ok(s) => {
            let s = s.trim().to_string();
            assert!(
                REVS.contains(&s.as_str()),
                "REV = {s:?} is not a supported revision; supported: {REVS:?}"
            );
            s
        }
        Err(_) => REVS[0].to_string(),
    };
    assert_eq!(active, "377");

    println!("cargo::rustc-cfg=rev=\"377\"");
    for id in SINCE {
        println!("cargo::rustc-cfg=since_{id}");
    }
    for id in BEFORE {
        println!("cargo::rustc-cfg=before_{id}");
    }
}

/// Maps a revision string to a valid cfg-identifier suffix (`"245.2"` -> `245_2`).
#[allow(dead_code)]
fn since_ident(rev: &str) -> String {
    rev.replace('.', "_")
}
