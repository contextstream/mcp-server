//! The zstd stream of a file that comes back, decoded in a process of its own.
//!
//! What is in a stream is the service's to say, and the decoder takes it as it comes. The release
//! build aborts on a panic, so a decoder that panicked in `run`'s own process on a stream it was
//! not written for would end `run` there: no line that says why, and the line as typed never run.
//! The decoder is therefore this program started again as the hidden subcommand `__zstd-decode`.
//! It reads the stream on its standard input and writes the file on its standard output, and
//! that is all it does: it is told no name and opens no file. Its parent writes what comes out,
//! no further than the size the service named, and checks its sha256. However a decoder ends,
//! `run` goes on: one that did not end well is a stream that did not come whole, the call is made
//! once more, and after that the line runs here as typed.
//!
//! The decode stays a stream, and the file is never held in memory. What the second process costs
//! is one more pipe for the file to cross: for a file of 1,108 MiB in an optimized build, decoding,
//! hashing and writing took 0.73 s on one thread of `run` and take 0.79 s this way, the hashing
//! now beside the decoding (measured 2026-12-10 on a 64-CPU machine; 0.88 s with the pipes at the
//! 64 KiB the kernel gives them).
//!
//! A frame whose window is over 128 MiB is refused: that is the decoder's own limit on the memory
//! a stream may ask for, and the service compresses with a smaller one.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsFd;
#[cfg(not(test))]
use std::os::fd::AsRawFd;

use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::StreamingDecoder;

/// The hidden subcommand that decodes one zstd stream, its standard input to its standard output.
pub(super) const SUBCOMMAND: &str = "__zstd-decode";
/// A test hook: set, the decoder ends as a panic in it ends in a release build, which is built
/// with `panic = "abort"`: its process is aborted.
pub(super) const ABORT_FOR_TESTS: &str = "CONTEXTSTREAM_TEST_DECODER_ABORTS";
/// The helper's exit when the stream is none it decodes: it said why on its standard error.
const NOT_DECODED: i32 = 1;
/// How much is read or written at once.
const CHUNK: usize = 1 << 20;
/// How much of what a decoder said on its way out is kept.
#[cfg(not(test))]
const SAID_MOST: u64 = 4096;
/// How much the pipes to and from a decoder hold, where the kernel allows it.
#[cfg(not(test))]
const PIPE_BYTES: libc::c_int = 1 << 20;

/// A decoder at work: the stream goes in at one end and the file comes out at the other.
pub(super) struct Decoder {
    /// Where the zstd stream goes in. Letting go of it ends the stream.
    pub packed: Box<dyn Write + Send>,
    /// Where the file comes out.
    pub file: Box<dyn Read + Send>,
    /// How its end is waited for.
    pub ending: Ending,
}

/// The end of a decoder, to wait for once its file was read.
pub(super) struct Ending {
    #[cfg(not(test))]
    process: std::process::Child,
    #[cfg(test)]
    thread: std::thread::JoinHandle<Result<(), String>>,
}

#[cfg(not(test))]
impl Decoder {
    /// Start a decoder: this program again, as [`SUBCOMMAND`].
    pub fn start() -> std::io::Result<Self> {
        let mut process = std::process::Command::new(super::bound::THIS_PROGRAM)
            .arg(SUBCOMMAND)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // What it says of a panic is read once its file was: it is kept to a few lines, so
            // that it never waits to say it.
            .env("RUST_BACKTRACE", "0")
            .spawn()?;
        match (process.stdin.take(), process.stdout.take()) {
            (Some(packed), Some(file)) => {
                // A pipe holds 64 KiB as the kernel makes it: a file of a gigabyte then comes
                // out in seventeen thousand reads. Asked to hold a mebibyte it comes in a
                // thousand. A pipe the kernel leaves as it is works the same, a little slower.
                for pipe in [packed.as_raw_fd(), file.as_raw_fd()] {
                    // SAFETY: fcntl with F_SETPIPE_SZ takes a descriptor, which this process
                    // holds open, and a size, and no pointer.
                    unsafe { libc::fcntl(pipe, libc::F_SETPIPE_SZ, PIPE_BYTES) };
                }
                Ok(Self {
                    packed: Box::new(packed),
                    file: Box::new(file),
                    ending: Ending { process },
                })
            }
            _ => {
                let _ = process.kill();
                let _ = process.wait();
                Err(std::io::Error::other("its streams could not be opened"))
            }
        }
    }
}

#[cfg(not(test))]
impl Ending {
    /// Wait for the decoder's end, and stop it first when `stop` says its file is not used. Why
    /// it did not end well, when it did not: what it said itself of a stream it could not
    /// decode, or how its process ended.
    pub fn wait(mut self, stop: bool) -> Result<(), String> {
        if stop {
            let _ = self.process.kill();
        }
        let mut said = Vec::new();
        if let Some(mut stderr) = self.process.stderr.take() {
            let _ = stderr.by_ref().take(SAID_MOST).read_to_end(&mut said);
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        }
        let status = self
            .process
            .wait()
            .map_err(|error| format!("its decoder could not be waited for ({error})"))?;
        if status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&said);
        let said = said
            .lines()
            .map(|line| line.trim().trim_start_matches("contextstream: "))
            .find_map(mcp_client::frames::display_text);
        Err(match (status.code(), said) {
            // Its own word on a stream it could not decode.
            (Some(NOT_DECODED), Some(said)) => said,
            (_, Some(said)) => format!("its decoder ended with {status}: {said}"),
            (_, None) => format!("its decoder ended with {status}"),
        })
    }
}

/// A unit test has no `contextstream-mcp` to start again: there the same decoder runs on a
/// thread, between two pipes as the process does.
#[cfg(test)]
impl Decoder {
    pub fn start() -> std::io::Result<Self> {
        let (packed, packed_in) = std::io::pipe()?;
        let (file, file_in) = std::io::pipe()?;
        let thread = std::thread::Builder::new().spawn(move || decode(packed, file_in))?;
        Ok(Self {
            packed: Box::new(packed_in),
            file: Box::new(file),
            ending: Ending { thread },
        })
    }
}

#[cfg(test)]
impl Ending {
    /// Wait for the decoder's end. One whose file is not read to its end learns that as it
    /// writes, or with the end of its stream.
    pub fn wait(self, _stop: bool) -> Result<(), String> {
        self.thread
            .join()
            .unwrap_or_else(|_| Err("its decoder stopped on what came".to_string()))
    }
}

/// `contextstream-mcp __zstd-decode`: its exit status, when this process was started as that.
pub(super) fn main_if_asked() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != OsStr::new(SUBCOMMAND) {
        return None;
    }
    if std::env::var_os(ABORT_FOR_TESTS).is_some_and(|value| !value.is_empty()) {
        std::process::abort();
    }
    // The streams themselves, and not the writer `println!` uses, which looks for the ends of
    // lines: a file is no text.
    let streams = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .and_then(|packed| Ok((packed, std::io::stdout().as_fd().try_clone_to_owned()?)));
    let decoded = match streams {
        Ok((packed, file)) => decode(File::from(packed), File::from(file)),
        Err(error) => Err(format!("the decoder could not use its streams ({error})")),
    };
    Some(match decoded {
        Ok(()) => 0,
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "contextstream: {why}");
            NOT_DECODED
        }
    })
}

/// Decode the zstd stream `packed` into `file`; why not, when it is no stream this client reads
/// or it breaks off. One stream may hold several frames, and frames to skip.
fn decode(packed: impl Read, mut file: impl Write) -> Result<(), String> {
    let unread = |error: std::io::Error| format!("it could not be read ({error})");
    let mut packed = BufReader::with_capacity(CHUNK, packed);
    let mut buffer = vec![0; CHUNK];
    while more(&mut packed).map_err(unread)? {
        if let Some(length) = decode_frame(&mut packed, &mut file, &mut buffer)? {
            let length = u64::from(length);
            let skipped = std::io::copy(&mut packed.by_ref().take(length), &mut std::io::sink())
                .map_err(unread)?;
            if skipped != length {
                return Err("it ended inside a frame to skip".to_string());
            }
        }
    }
    file.flush().map_err(passed_on)
}

/// Decode the frame that begins here into `file`; for a frame to skip, how long it is.
fn decode_frame(
    packed: &mut impl Read,
    file: &mut impl Write,
    buffer: &mut [u8],
) -> Result<Option<u32>, String> {
    let mut frame = match StreamingDecoder::new(packed) {
        Ok(frame) => frame,
        Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
            length,
            ..
        })) => return Ok(Some(length)),
        Err(error) => {
            return Err(format!("it is no zstd stream this client reads ({error})"));
        }
    };
    loop {
        let read = frame
            .read(buffer)
            .map_err(|error| format!("it broke off ({error})"))?;
        if read == 0 {
            return Ok(None);
        }
        file.write_all(&buffer[..read]).map_err(passed_on)?;
    }
}

/// Why what a stream decodes to went no further: its reader is gone, or stopped reading.
fn passed_on(error: std::io::Error) -> String {
    format!("what it decodes to could not be passed on ({error})")
}

/// Whether more of the stream is to come: it waits for it when it must.
fn more(packed: &mut impl BufRead) -> std::io::Result<bool> {
    loop {
        match packed.fill_buf() {
            Ok(next) => return Ok(!next.is_empty()),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(bytes: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
    }

    /// A frame to skip: its magic number, its length and that many bytes.
    fn to_skip(bytes: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x50, 0x2a, 0x4d, 0x18];
        frame.extend((bytes.len() as u32).to_le_bytes());
        frame.extend_from_slice(bytes);
        frame
    }

    #[test]
    fn a_stream_of_frames_is_decoded_to_one_file_and_a_frame_to_skip_is_skipped() {
        let (one, two) = (b"first half ".repeat(40_000), b"second half".repeat(3));
        let stream = [
            packed(&one),
            to_skip(&[7; 70_000]),
            packed(&two),
            to_skip(&[]),
        ]
        .concat();
        let mut file = Vec::new();
        assert_eq!(decode(stream.as_slice(), &mut file), Ok(()));
        assert!(file == [one, two].concat());
        // No stream at all is the file of no bytes.
        let mut none = Vec::new();
        assert_eq!(decode(std::io::empty(), &mut none), Ok(()));
        assert!(none.is_empty());
    }

    #[test]
    fn a_stream_that_is_no_zstd_or_breaks_off_says_which() {
        let whole = packed(&b"a test executable".repeat(1000));
        let said = |stream: &[u8]| decode(stream, std::io::sink()).expect_err("no stream");
        let no_zstd = said(b"#!/bin/sh\nexit 0\n");
        assert!(
            no_zstd.starts_with("it is no zstd stream this client reads ("),
            "{no_zstd}"
        );
        let cut = said(&whole[..whole.len() / 2]);
        assert!(cut.starts_with("it broke off ("), "{cut}");
        let mut skip = to_skip(&[1, 2, 3]);
        skip.truncate(skip.len() - 1);
        assert_eq!(said(&skip), "it ended inside a frame to skip");
        // Bytes after the last frame are no frame.
        let trailing = said(&[whole.as_slice(), b"more".as_slice()].concat());
        assert!(
            trailing.starts_with("it is no zstd stream this client reads ("),
            "{trailing}"
        );
    }

    /// What it decodes to goes no further once its reader is gone: it ends, and does not wait.
    #[test]
    fn a_decoder_whose_file_is_not_read_ends() {
        let stream = packed(&vec![0; 8 << 20]);
        let Decoder {
            packed: mut stream_in,
            file,
            ending,
        } = Decoder::start().unwrap();
        drop(file);
        // The stream may or may not be taken whole before the decoder ends.
        let _ = stream_in.write_all(&stream);
        drop(stream_in);
        let why = ending.wait(true).expect_err("its file was not read");
        assert!(
            why.starts_with("what it decodes to could not be passed on ("),
            "{why}"
        );
    }
}
