//! The page side: starts the workers and splits each job's nonce space between
//! them.

use std::fmt;

use futures_channel::mpsc::{UnboundedReceiver, unbounded};
use futures_util::StreamExt;
use nostr_pow::{NONCE_LIMIT, UnsignedEvent, leading_zero_bits};
use wasm_bindgen::prelude::*;
use web_sys::{ErrorEvent, Event, MessageEvent, Worker, WorkerOptions, WorkerType};

use crate::{Request, Response};

/// Where the page serves the worker's files.
#[derive(Clone, Debug)]
pub struct WorkerUrls {
    /// `js/bootstrap.js` from this crate.
    pub bootstrap: String,
    /// The wasm-bindgen glue script from the worker build.
    pub glue: String,
    /// The wasm binary from the worker build.
    pub wasm: String,
}

/// Progress of a mining job, across all workers.
#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub tries: u64,
    /// Milliseconds since the job was sent to the workers.
    pub elapsed_ms: f64,
}

impl Progress {
    pub fn hashes_per_sec(&self) -> f64 {
        if self.elapsed_ms > 0.0 {
            self.tries as f64 * 1000.0 / self.elapsed_ms
        } else {
            0.0
        }
    }
}

#[derive(Debug)]
pub enum PowError {
    /// A worker couldn't be created.
    Spawn(String),
    /// A worker failed to load or start.
    Worker(String),
    /// A worker returned an event that doesn't meet the difficulty.
    Invalid,
    /// The workers' messages stopped arriving.
    Closed,
}

impl fmt::Display for PowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(message) => write!(f, "couldn't create a worker: {message}"),
            Self::Worker(message) => write!(f, "a worker failed: {message}"),
            Self::Invalid => f.write_str("a worker returned an invalid solution"),
            Self::Closed => f.write_str("the workers stopped responding"),
        }
    }
}

impl std::error::Error for PowError {}

/// A suitable number of workers: one per logical core, leaving one for the
/// page.
pub fn default_worker_count() -> usize {
    let cores = web_sys::window()
        .map(|window| window.navigator().hardware_concurrency())
        .unwrap_or(1.0) as usize;
    cores.saturating_sub(1).max(1)
}

type Handlers = (Closure<dyn Fn(MessageEvent)>, Closure<dyn Fn(Event)>);

enum Notice {
    Message(Response),
    Error(String),
}

/// A set of mining workers. The workers stop when the pool is dropped.
pub struct PowPool {
    workers: Vec<Worker>,
    notices: UnboundedReceiver<(usize, Notice)>,
    ready: usize,
    next_job: u32,
    _handlers: Vec<Handlers>,
}

impl PowPool {
    /// Starts `count` workers (at least one). They load in the background;
    /// [`PowPool::mine`] waits for them.
    pub fn new(urls: &WorkerUrls, count: usize) -> Result<Self, PowError> {
        let url = format!(
            "{}?glue={}&wasm={}",
            urls.bootstrap,
            js_sys::encode_uri_component(&urls.glue),
            js_sys::encode_uri_component(&urls.wasm),
        );
        let options = WorkerOptions::new();
        options.set_type(WorkerType::Module);

        let (sender, notices) = unbounded();
        let mut workers = Vec::new();
        let mut handlers = Vec::new();
        for index in 0..count.max(1) {
            let worker = Worker::new_with_options(&url, &options)
                .map_err(|error| PowError::Spawn(format!("{error:?}")))?;

            let on_message = {
                let sender = sender.clone();
                Closure::<dyn Fn(MessageEvent)>::new(move |message: MessageEvent| {
                    let Some(text) = message.data().as_string() else {
                        return;
                    };
                    if let Ok(response) = serde_json::from_str(&text) {
                        let _ = sender.unbounded_send((index, Notice::Message(response)));
                    }
                })
            };
            let on_error = {
                let sender = sender.clone();
                Closure::<dyn Fn(Event)>::new(move |event: Event| {
                    let message = event
                        .dyn_ref::<ErrorEvent>()
                        .map(ErrorEvent::message)
                        .unwrap_or_else(|| "the worker script failed to load".to_owned());
                    let _ = sender.unbounded_send((index, Notice::Error(message)));
                })
            };
            worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
            worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));

            workers.push(worker);
            handlers.push((on_message, on_error));
        }

        Ok(Self {
            workers,
            notices,
            ready: 0,
            next_job: 0,
            _handlers: handlers,
        })
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Mines `event` to `difficulty` bits on every worker, keeping
    /// `created_at` at the workers' clock plus `clock_offset` seconds. Any
    /// existing nonce tag is replaced. Calls `on_progress` as the workers
    /// report. Dropping the future cancels the job.
    pub async fn mine(
        &mut self,
        event: UnsignedEvent,
        difficulty: u8,
        clock_offset: i64,
        mut on_progress: impl FnMut(Progress),
    ) -> Result<UnsignedEvent, PowError> {
        while self.ready < self.workers.len() {
            match self.notices.next().await.ok_or(PowError::Closed)?.1 {
                Notice::Message(Response::Ready) => self.ready += 1,
                Notice::Message(Response::Failed { message }) | Notice::Error(message) => {
                    return Err(PowError::Worker(message));
                }
                Notice::Message(_) => {}
            }
        }

        let job = self.next_job;
        self.next_job = self.next_job.wrapping_add(1);
        let count = self.workers.len() as u64;
        let share = NONCE_LIMIT / count;
        for (index, worker) in (0..count).zip(&self.workers) {
            let end = if index + 1 == count {
                NONCE_LIMIT
            } else {
                (index + 1) * share
            };
            post(
                worker,
                &Request::Mine {
                    job,
                    event: event.clone(),
                    difficulty,
                    clock_offset,
                    start: index * share,
                    end,
                },
            );
        }
        let _cancel = CancelOnDrop {
            workers: &self.workers,
            job,
        };

        let started = js_sys::Date::now();
        let mut tries = vec![0; self.workers.len()];
        loop {
            let (index, notice) = self.notices.next().await.ok_or(PowError::Closed)?;
            match notice {
                Notice::Message(Response::Found { job: found, event }) if found == job => {
                    if leading_zero_bits(&event.id()) < u32::from(difficulty) {
                        return Err(PowError::Invalid);
                    }
                    return Ok(event);
                }
                Notice::Message(Response::Progress { job: current, tries: done })
                    if current == job =>
                {
                    tries[index] = done;
                    on_progress(Progress {
                        tries: tries.iter().sum(),
                        elapsed_ms: js_sys::Date::now() - started,
                    });
                }
                Notice::Message(Response::Failed { message }) | Notice::Error(message) => {
                    return Err(PowError::Worker(message));
                }
                Notice::Message(_) => {}
            }
        }
    }
}

impl Drop for PowPool {
    fn drop(&mut self) {
        for worker in &self.workers {
            worker.terminate();
        }
    }
}

/// Cancels a job on every worker when mining ends, however it ends.
struct CancelOnDrop<'a> {
    workers: &'a [Worker],
    job: u32,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        for worker in self.workers {
            post(worker, &Request::Cancel { job: self.job });
        }
    }
}

fn post(worker: &Worker, request: &Request) {
    let text = serde_json::to_string(request).expect("requests serialize");
    let _ = worker.post_message(&JsValue::from_str(&text));
}
