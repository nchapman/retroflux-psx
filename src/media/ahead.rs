// SPDX-License-Identifier: GPL-2.0-or-later
//! Decodes the next hunk on a thread while a program reads the current one.
//!
//! A drive takes tens of milliseconds to get through a hunk, but decoding one
//! can take a good part of a frame.
use super::decode;
use chd::Chd;
use std::io::{self, Read, Seek};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

#[derive(Default)]
struct Hunk {
    number: Option<u32>,
    bytes: Vec<u8>,
}

struct Decoder<R: Read + Seek> {
    image: Chd<R>,
    compressed: Vec<u8>,
    next: Hunk,
}

impl<R: Read + Seek> Decoder<R> {
    fn decode(&mut self, hunk: u32) -> io::Result<()> {
        // A failure can leave part of another hunk.
        self.next.number = None;
        let bytes = &mut self.next.bytes;
        bytes.resize(self.image.header().hunk_size() as usize, 0);
        let size = decode(|| {
            let mut hunk = self.image.hunk(hunk)?;
            hunk.read_hunk_in(&mut self.compressed, bytes)
        })?;
        if size != bytes.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.next.number = Some(hunk);
        Ok(())
    }
}

struct Thread<R: Read + Seek> {
    jobs: Option<Sender<(Box<Decoder<R>>, u32)>>,
    returns: Receiver<Box<Decoder<R>>>,
    handle: Option<JoinHandle<()>>,
}

impl<R: Read + Seek + Send + 'static> Thread<R> {
    fn spawn() -> Option<Self> {
        let (jobs, work) = channel::<(Box<Decoder<R>>, u32)>();
        let (returner, returns) = channel();
        let run = move || {
            for (mut decoder, hunk) in work {
                // Whoever needs this hunk tries again and gets the error.
                let _ = decoder.decode(hunk);
                if returner.send(decoder).is_err() {
                    break;
                }
            }
        };
        let thread = std::thread::Builder::new().name("psx-disc".into());
        let handle = thread.spawn(run).ok()?;
        Some(Self {
            jobs: Some(jobs),
            returns,
            handle: Some(handle),
        })
    }
}

// The library may be unloaded next, so its thread has to end first.
impl<R: Read + Seek> Drop for Thread<R> {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(super) struct Hunks<R: Read + Seek> {
    /// Away while the thread decodes.
    decoder: Option<Box<Decoder<R>>>,
    current: Hunk,
    count: u32,
    size: usize,
    /// None inside if there is no core to spare.
    thread: Option<Option<Thread<R>>>,
}

impl<R: Read + Seek> Hunks<R> {
    pub fn new(image: Chd<R>) -> Self {
        let header = image.header();
        Self {
            count: header.hunk_count(),
            size: header.hunk_size() as usize,
            decoder: Some(Box::new(Decoder {
                image,
                compressed: Vec::new(),
                next: Hunk::default(),
            })),
            current: Hunk::default(),
            thread: None,
        }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    fn home(&mut self) -> &mut Decoder<R> {
        if self.decoder.is_none() {
            let thread = self.thread.as_ref().and_then(Option::as_ref);
            let returned = thread.and_then(|thread| thread.returns.recv().ok());
            self.decoder = Some(returned.expect("the disc's thread failed"));
        }
        self.decoder.as_mut().expect("home by now")
    }

    #[cfg(test)]
    pub fn source(&mut self) -> &mut R {
        self.home().image.inner()
    }
}

impl<R: Read + Seek + Send + 'static> Hunks<R> {
    /// # Errors
    /// Host read and decode failures of this very hunk.
    pub fn read(&mut self, hunk: u32) -> io::Result<&[u8]> {
        if self.current.number != Some(hunk) {
            let follows = self.current.number.is_some_and(|last| last + 1 == hunk);
            let decoder = self.home();
            if decoder.next.number != Some(hunk) {
                decoder.decode(hunk)?;
            }
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::MediaHunksDecoded, 1);
            let decoder = self.decoder.as_mut().expect("home by now");
            std::mem::swap(&mut self.current, &mut decoder.next);
            if follows && hunk + 1 < self.count {
                self.look_ahead(hunk + 1);
            }
        }
        Ok(&self.current.bytes)
    }

    fn look_ahead(&mut self, hunk: u32) {
        let thread = self.thread.get_or_insert_with(|| {
            // Profiles count work where it is done.
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            (cores > 1 && !cfg!(feature = "profile"))
                .then(Thread::spawn)
                .flatten()
        });
        if let Some(jobs) = thread.as_ref().and_then(|thread| thread.jobs.as_ref())
            && let Some(decoder) = self.decoder.take()
            && let Err(unsent) = jobs.send((decoder, hunk))
        {
            self.decoder = Some(unsent.0.0);
        }
    }
}
