/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `logs`: the tail of a service's log, or follow it with `-f`.

use std::fs::File;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::SERVICES;

#[derive(clap::Args)]
pub(crate) struct Args {
    pub(crate) service: String,
    #[arg(short, long)]
    pub(crate) follow: bool,
}

pub(crate) fn run(deployment: &LocalDeployment, args: Args) -> Result<()> {
    if !SERVICES.contains(&args.service.as_str()) {
        bail!("unknown service {}", args.service);
    }
    let path = deployment
        .dir
        .join("logs")
        .join(format!("{}.log", args.service));
    if args.follow {
        let mut stdout = std::io::stdout();
        let mut offset = 0;
        loop {
            offset = copy_new_bytes(&path, offset, &mut stdout)?;
            stdout.flush()?;
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    } else {
        println!("{}", services::tail(&path, 100));
        Ok(())
    }
}

/// Copy the bytes of `path` past `offset` to `out` unchanged and return the
/// new offset. A file shorter than `offset` was truncated or replaced, so it
/// is copied again from the start.
fn copy_new_bytes(path: &Path, offset: u64, out: &mut impl Write) -> Result<u64> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    let len = file
        .metadata()
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    let offset = if len < offset { 0 } else { offset };
    file.seek(SeekFrom::Start(offset))
        .with_context(|| format!("seeking in {}", path.display()))?;
    let copied = std::io::copy(&mut file.take(len - offset), out)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(offset + copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_new_bytes_follows_appends_and_truncation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("svc.log");
        let mut out = Vec::new();

        assert_eq!(
            copy_new_bytes(&log, 0, &mut out).expect("missing log"),
            0,
            "a missing log has nothing to copy"
        );

        std::fs::write(&log, b"abc").expect("write");
        let offset = copy_new_bytes(&log, 0, &mut out).expect("first copy");
        assert_eq!(offset, 3);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .and_then(|mut f| f.write_all(b"\xffd"))
            .expect("append");
        let offset = copy_new_bytes(&log, offset, &mut out).expect("copy append");
        assert_eq!(offset, 5);
        assert_eq!(
            out, b"abc\xffd",
            "appended bytes, undecodable ones included, are copied once"
        );

        std::fs::write(&log, b"x").expect("truncate");
        out.clear();
        let offset = copy_new_bytes(&log, offset, &mut out).expect("copy after truncation");
        assert_eq!(offset, 1);
        assert_eq!(out, b"x", "a truncated log is copied again from the start");
    }
}
