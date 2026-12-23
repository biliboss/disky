//! Read-only probe of the in-use check, for a real machine.
//!
//! Takes ONE snapshot of the process table with `disky::in_use` and prints how
//! long it took, how many processes were seen, and how many refused to be
//! inspected (your own, and other users'), or the error if no snapshot could be
//! taken. With paths as arguments it also prints who uses each of them. It only
//! reads: it never deletes, moves or writes anything.
//!
//! ```text
//! cargo run --example in_use_probe
//! cargo run --example in_use_probe -- ~/project/node_modules /tmp
//! ```
//!
//! Exit code 0 when a snapshot was taken, 1 when it was not.

use disky::in_use::{ProcessSnapshot, Usage, DEFAULT_TIMEOUT};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    let started = Instant::now();
    let snapshot = match ProcessSnapshot::take(DEFAULT_TIMEOUT) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            println!("snapshot failed after {:.0?}: {error}", started.elapsed());
            return ExitCode::from(1);
        }
    };
    let elapsed = started.elapsed();

    let own: Vec<_> = snapshot.not_inspected.iter().filter(|n| n.own).collect();
    let other = snapshot.not_inspected.len() - own.len();
    println!("snapshot time:        {elapsed:.1?}");
    println!("processes seen:       {}", snapshot.processes_seen);
    println!("refused, your own:    {}", own.len());
    println!("refused, other users: {other}");
    for n in own.iter().take(10) {
        println!("  own: {}", n.holder);
    }

    for path in std::env::args_os().skip(1).map(PathBuf::from) {
        match snapshot.check(&path) {
            Usage::Free => println!("{}: free", path.display()),
            Usage::InUse(holders) => {
                let who: Vec<String> = holders.iter().map(|h| h.to_string()).collect();
                println!("{}: in use by {}", path.display(), who.join(", "));
            }
            Usage::Unknown(why) => println!("{}: unknown ({why})", path.display()),
        }
    }
    ExitCode::SUCCESS
}
