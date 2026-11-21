//! `btu`: BackThatUp command-line entry point.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use btu_scan::{drives, human_bytes, tree};

const USAGE: &str = "\
BackThatUp - all-in-one backup tool for Windows

USAGE:
    btu <command> [options]

COMMANDS:
    drives                  List drives with type, filesystem and free space
    scan <path> [--top N]   Size of a folder, its biggest children and largest files
    version                 Print version
    help                    Show this help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => {
            print!("{USAGE}");
            Ok(())
        }
        Some("version" | "-V" | "--version") => {
            println!("btu {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("drives") => cmd_drives(),
        Some("scan") => cmd_scan(&args[1..]),
        Some(other) => Err(format!("unknown command '{other}'. Try 'btu help'.")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_drives() -> Result<(), String> {
    println!(
        "{:<5} {:<10} {:<6} {:>11} {:>11} {:>6}  Label",
        "Drive", "Type", "FS", "Size", "Free", "Free%"
    );
    for d in drives::list() {
        let (size, free, pct) = match (d.total, d.free) {
            (Some(t), Some(f)) if t > 0 => (
                human_bytes(t),
                human_bytes(f),
                format!("{:.0}%", f as f64 * 100.0 / t as f64),
            ),
            _ => ("-".into(), "-".into(), "-".into()),
        };
        println!(
            "{:<5} {:<10} {:<6} {:>11} {:>11} {:>6}  {}",
            d.root,
            d.kind.as_str(),
            d.filesystem,
            size,
            free,
            pct,
            d.label
        );
    }
    Ok(())
}

fn cmd_scan(args: &[String]) -> Result<(), String> {
    let mut path: Option<PathBuf> = None;
    let mut top = 20usize;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--top" => {
                top = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--top needs a number")?;
            }
            s if s.starts_with("--") => return Err(format!("unknown option '{s}'")),
            s => {
                if path.replace(PathBuf::from(s)).is_some() {
                    return Err("scan takes one path".into());
                }
            }
        }
    }
    let path = path.ok_or("scan needs a path, e.g. 'btu scan D:\\'")?;
    if !path.is_dir() {
        return Err(format!("not a folder: {}", path.display()));
    }

    let t0 = Instant::now();
    let r = tree::scan(&path, top);
    let secs = t0.elapsed().as_secs_f64();

    println!("{}", path.display());
    println!(
        "  {} in {} files, {} folders  ({:.1}s, {} unreadable, {} links skipped)",
        human_bytes(r.bytes),
        r.files,
        r.dirs,
        secs,
        r.errors,
        r.skipped_links
    );

    println!("\nLargest entries:");
    for c in r.children.iter().take(top) {
        let pct = if r.bytes > 0 {
            c.bytes as f64 * 100.0 / r.bytes as f64
        } else {
            0.0
        };
        let name = c
            .path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        println!("  {:>11} {:>5.1}%  {}", human_bytes(c.bytes), pct, name);
    }

    println!("\nLargest files:");
    for (bytes, p) in &r.largest {
        println!("  {:>11}  {}", human_bytes(*bytes), p.display());
    }
    Ok(())
}
