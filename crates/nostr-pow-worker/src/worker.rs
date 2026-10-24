//! The worker side: mines one job at a time in batches, yielding to the event
//! loop between batches so that new jobs and cancellations arrive.

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Date, Promise};
use nostr_pow::{Job, Step};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{DedicatedWorkerGlobalScope, MessageEvent};

use crate::{Request, Response};

/// Target duration of one batch. Longer batches lose less time to yielding;
/// shorter ones notice cancellations sooner.
const BATCH_MS: f64 = 50.0;

/// Minimum time between progress messages.
const PROGRESS_MS: f64 = 250.0;

struct Active {
    id: u32,
    job: Job,
    clock_offset: i64,
}

#[derive(Default)]
struct State {
    active: Option<Active>,
    mining: bool,
}

/// Starts the worker. Called by `js/bootstrap.js` once the module is loaded.
#[wasm_bindgen]
pub fn run_worker() {
    let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    let state = Rc::new(RefCell::new(State::default()));

    let on_message = {
        let scope = scope.clone();
        Closure::<dyn Fn(MessageEvent)>::new(move |message: MessageEvent| {
            let Some(text) = message.data().as_string() else {
                return;
            };
            let Ok(request) = serde_json::from_str::<Request>(&text) else {
                return;
            };
            let mut s = state.borrow_mut();
            match request {
                Request::Mine {
                    job,
                    event,
                    difficulty,
                    clock_offset,
                    start,
                    end,
                } => {
                    s.active = Some(Active {
                        id: job,
                        job: Job::new(event, difficulty, start..end),
                        clock_offset,
                    });
                    if !s.mining {
                        s.mining = true;
                        wasm_bindgen_futures::spawn_local(mine(scope.clone(), state.clone()));
                    }
                }
                Request::Cancel { job } => {
                    if s.active.as_ref().is_some_and(|active| active.id == job) {
                        s.active = None;
                    }
                }
            }
        })
    };
    scope.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The handler lives as long as the worker.
    on_message.forget();

    post(&scope, &Response::Ready);
}

async fn mine(scope: DedicatedWorkerGlobalScope, state: Rc<RefCell<State>>) {
    let mut batch: u64 = 10_000;
    let mut last_progress = 0.0;
    loop {
        let started = Date::now();
        let (id, step, tries) = {
            let mut s = state.borrow_mut();
            let Some(active) = s.active.as_mut() else {
                s.mining = false;
                return;
            };
            let now = (started / 1000.0).floor() as i64 + active.clock_offset;
            let step = active.job.step(now.max(0) as u64, batch);
            (active.id, step, active.job.tries())
        };
        let elapsed = Date::now() - started;

        match step {
            Step::Found(event) => {
                state.borrow_mut().active = None;
                post(&scope, &Response::Found { job: id, event });
            }
            // An exhausted range starts over when the second changes.
            Step::Continue | Step::Exhausted => {
                if started - last_progress >= PROGRESS_MS {
                    post(&scope, &Response::Progress { job: id, tries });
                    last_progress = started;
                }
            }
        }

        if elapsed < BATCH_MS / 2.0 {
            batch = batch.saturating_mul(2);
        } else if elapsed > BATCH_MS * 2.0 {
            batch = (batch / 2).max(1);
        }
        yield_now(&scope).await;
    }
}

async fn yield_now(scope: &DedicatedWorkerGlobalScope) {
    let promise = Promise::new(&mut |resolve, _| {
        let _ = scope.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0);
    });
    let _ = JsFuture::from(promise).await;
}

fn post(scope: &DedicatedWorkerGlobalScope, response: &Response) {
    let text = serde_json::to_string(response).expect("responses serialize");
    let _ = scope.post_message(&JsValue::from_str(&text));
}
