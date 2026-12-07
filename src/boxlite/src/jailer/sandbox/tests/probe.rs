//! Static test executable: exercises sandbox mounts without host shell dependencies.

use std::env;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next(), args.next(), args.next()) {
        (None, None, None, None) => {
            let mut output = io::stdout().lock();
            let library_path = env::var("LD_LIBRARY_PATH").map_err(io::Error::other)?;
            write!(output, "{library_path}:")?;
            io::copy(
                &mut File::open("/run/boxlite-shim/libkrunfw.so.5")?,
                &mut output,
            )?;
        }
        (Some(mode), Some(path), None, None) if mode == "read" => {
            io::copy(&mut File::open(path)?, &mut io::stdout().lock())?;
        }
        (Some(mode), Some(readonly), Some(writable), None) if mode == "mounts" => {
            match File::create(Path::new(&readonly).join("probe.txt")) {
                Err(error) if error.kind() == io::ErrorKind::ReadOnlyFilesystem => {}
                Err(error) => return Err(error),
                Ok(_) => return Err(io::Error::other("read-only mount accepted a write")),
            }
            File::create(Path::new(&writable).join("probe.txt"))?;
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected no arguments, read PATH, or mounts RO_DIRECTORY RW_DIRECTORY",
            ));
        }
    }
    Ok(())
}
