//! One-shot PDF extractor. The gateway is responsible for the wall-clock deadline and reaping.

use serde::Serialize;
use std::io::{self, Read, Write};
use std::process::ExitCode;

#[path = "pdf_worker/extract.rs"]
mod extract;

const MAX_INPUT_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Error {
    Malformed,
    Encrypted,
    Limit,
    NoText,
    Unavailable,
}

type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Serialize)]
#[serde(untagged)]
enum Response {
    Success(extract::Extraction),
    Failure { error: Error },
}

fn main() -> ExitCode {
    // In particular, never print parser panic payloads or input-dependent diagnostics.
    std::panic::set_hook(Box::new(|_| {}));
    let mut args = std::env::args_os().skip(1);
    let allow_empty_pages = match args.next() {
        None => false,
        Some(flag) if flag == "--allow-empty-pages" && args.next().is_none() => true,
        Some(_) => return ExitCode::FAILURE,
    };
    let result = configure_limits().and_then(|()| {
        std::panic::catch_unwind(|| {
            let input = read_input(io::stdin().lock())?;
            extract::extract(&input, allow_empty_pages)
        })
        .unwrap_or(Err(Error::Malformed))
    });
    let response = match result {
        Ok(extraction) => Response::Success(extraction),
        Err(error) => Response::Failure { error },
    };
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    if serde_json::to_writer(&mut stdout, &response).is_err() || stdout.flush().is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn read_input(mut input: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut input)
        .take(MAX_INPUT_BYTES as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Unavailable)?;
    if bytes.len() == MAX_INPUT_BYTES {
        let mut extra = [0];
        match input.read_exact(&mut extra) {
            Ok(()) => return Err(Error::Limit),
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(_) => return Err(Error::Unavailable),
        }
    }
    Ok(bytes)
}

fn configure_limits() -> Result<()> {
    // RLIMIT_AS is enforced on Linux; elsewhere OS address-space enforcement is not portable.
    // CPU and core dump limits are set on Unix. All platforms need the gateway's wall clock cap.
    #[cfg(unix)]
    {
        // libc's resource argument is not the same integer type everywhere.
        let cap = |resource, max| {
            let mut limits = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `limits` is valid writable storage for getrlimit.
            if unsafe { libc::getrlimit(resource, &mut limits) } != 0 {
                return Err(Error::Unavailable);
            }
            limits.rlim_cur = limits.rlim_cur.min(max);
            limits.rlim_max = limits.rlim_max.min(max);
            // SAFETY: `limits` is fully initialized, passed read-only and lives for the call.
            if unsafe { libc::setrlimit(resource, &limits) } == 0 {
                Ok(())
            } else {
                Err(Error::Unavailable)
            }
        };
        cap(libc::RLIMIT_CORE, 0)?;
        cap(libc::RLIMIT_CPU, 2)?;
        #[cfg(target_os = "linux")]
        cap(libc::RLIMIT_AS, 256 * 1024 * 1024)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "pdf_worker/tests.rs"]
mod tests;
