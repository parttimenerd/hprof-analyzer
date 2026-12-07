//! `hprof-redact` — standalone heap dump redactor.
//!
//! Usage:
//!   hprof-redact <INPUT> <OUTPUT>          # lean mode (default)
//!   hprof-redact --complete <INPUT> <OUTPUT>
//!   hprof-redact --check <INPUT>
//!   hprof-redact - <OUTPUT>                # stdin → file
//!   hprof-redact <INPUT> -                 # file → stdout
//!   hprof-redact - -                       # stdin → stdout
//!
//! Supported input: .hprof, .hprof.gz (auto-detected by magic bytes).
//! Output compression inferred from extension: .hprof (raw), .gz (gzip), - (stdout raw).

#![allow(dead_code, unused_imports)]

mod reader;
mod redact_impl;
mod source;
mod types;

use std::{
    io::{self, Read, Write},
    process,
};

use redact_impl::{RedactMode, check_redacted, redact};
use source::HprofSource;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HELP: &str = "\
hprof-redact: zeroes primitive values in a Java heap dump, preserves the object graph

Usage: hprof-redact [OPTIONS] <INPUT> <OUTPUT>
       hprof-redact --check <INPUT>

Arguments:
  <INPUT>   .hprof or .hprof.gz file, or '-' for stdin
  <OUTPUT>  .hprof or .hprof.gz file, or '-' for stdout

Options:
      --complete  Two-pass mode: also zeros scalar instance/static fields
      --check     Check if INPUT is already redacted (exit 0=yes 1=no 2=error)
  -h, --help      Print this help
  -V, --version   Print version
";

struct Cli {
    complete: bool,
    check: bool,
    input: Option<String>,
    output: Option<String>,
}

fn parse_args() -> Cli {
    let mut cli = Cli {
        complete: false,
        check: false,
        input: None,
        output: None,
    };
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--complete" => cli.complete = true,
            "--check" => cli.check = true,
            "-h" | "--help" => {
                print!("{HELP}");
                process::exit(0);
            }
            "-V" | "--version" => {
                println!("hprof-redact {VERSION}");
                process::exit(0);
            }
            s if s.starts_with('-') && s.len() > 1 && s != "-" => {
                eprintln!("hprof-redact: unknown option: {s}\nTry --help for usage.");
                process::exit(2);
            }
            _ => {
                if cli.input.is_none() {
                    cli.input = Some(arg);
                } else if cli.output.is_none() {
                    cli.output = Some(arg);
                } else {
                    eprintln!("hprof-redact: unexpected argument: {arg}\nTry --help for usage.");
                    process::exit(2);
                }
            }
        }
    }
    if cli.check {
        if cli.input.is_none() {
            eprintln!("hprof-redact: --check requires INPUT\nTry --help for usage.");
            process::exit(2);
        }
    } else if cli.input.is_none() || cli.output.is_none() {
        eprintln!("hprof-redact: INPUT and OUTPUT are required\nTry --help for usage.");
        process::exit(2);
    }
    cli
}

fn read_stdin() -> io::Result<HprofSource> {
    let mut buf = Vec::new();
    io::stdin().read_to_end(&mut buf)?;
    Ok(HprofSource::from_bytes(buf, "stdin.hprof"))
}

fn run_check(input: &str) {
    let source: HprofSource = if input == "-" {
        match read_stdin() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("hprof-redact: {e}");
                process::exit(2);
            }
        }
    } else {
        HprofSource::from(input)
    };
    match check_redacted(&source) {
        Ok(true) => {
            println!("redacted");
            process::exit(0);
        }
        Ok(false) => {
            println!("not redacted");
            process::exit(1);
        }
        Err(e) => {
            eprintln!("hprof-redact: {e}");
            process::exit(2);
        }
    }
}

fn main() {
    let cli = parse_args();
    if cli.check {
        run_check(cli.input.as_deref().unwrap());
        return;
    }
    let input = cli.input.unwrap();
    let output = cli.output.unwrap();
    let mode = if cli.complete {
        RedactMode::Complete
    } else {
        RedactMode::Lean
    };
    if let Err(e) = run(&input, &output, mode) {
        eprintln!("hprof-redact: {e}");
        process::exit(1);
    }
}

fn run(input: &str, output: &str, mode: RedactMode) -> io::Result<()> {
    let progress = |_: &str, _: f64| {};
    let source: HprofSource = if input == "-" {
        read_stdin()?
    } else {
        HprofSource::from(input)
    };
    let lower = output.to_ascii_lowercase();
    let stats = if output == "-" {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let s = redact(&source, &mut out, mode, true, progress)?;
        out.flush()?;
        s
    } else if lower.ends_with(".gz") {
        let file = std::fs::File::create(output)?;
        redact(
            &source,
            flate2::write::GzEncoder::new(file, flate2::Compression::best()),
            mode,
            true,
            progress,
        )?
    } else {
        redact(
            &source,
            std::fs::File::create(output)?,
            mode,
            true,
            progress,
        )?
    };
    if stats.unknown_class_instances > 0 {
        eprintln!(
            "\x1b[1;33m⚠ {} instance(s) had no CLASS_DUMP — bodies copied verbatim.\x1b[0m",
            stats.unknown_class_instances
        );
    }
    Ok(())
}
