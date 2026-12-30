use crate::encode::{self, Event, Job};
use std::{
    path::Path,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub enum Update {
    Progress(usize, Event),
    Finished(usize, crate::config::Result<()>),
}

pub struct Schedule<'a> {
    pub logs: &'a Path,
    pub jobs: &'a [Job],
    pub cancel: &'a [Arc<AtomicBool>],
    pub ffmpeg: &'a Path,
    pub gain: Option<&'a Path>,
    pub captions: Option<&'a Path>,
    pub simultaneous: bool,
    pub minimum_fps: f64,
    pub metadata_jobs: usize,
}

struct Dispatch {
    next: usize,
    active: usize,
    limit: usize,
    sample: (f64, usize),
    started: Instant,
    measured: bool,
}

impl Schedule<'_> {
    pub fn run(&self, send: impl Fn(Update) + Sync) {
        let metadata = self.jobs.iter().all(|job| job.replace);
        let audio_only = self
            .jobs
            .iter()
            .all(|job| job.fps.is_none() && !job.args.iter().any(|arg| arg == "-c:v:0"));
        let adaptive = !metadata
            && self.simultaneous
            && self.minimum_fps > 0.0
            && self.jobs.len() > 1
            && self.jobs.iter().all(|job| {
                job.args.windows(2).any(|args| {
                    args[0] == "-c:v:0"
                        && args[1].to_str().is_some_and(|arg| arg.ends_with("_nvenc"))
                })
            });
        let threads = if metadata {
            self.metadata_jobs.max(1)
        } else if adaptive {
            12
        } else if audio_only && self.simultaneous {
            4
        } else {
            1
        }
        .min(self.jobs.len());
        let state = Mutex::new(Dispatch {
            next: 0,
            active: 0,
            limit: if adaptive { 1 } else { threads },
            sample: (0.0, 0),
            started: Instant::now(),
            measured: !adaptive,
        });
        let available = Condvar::new();
        thread::scope(|scope| {
            for _ in 0..threads {
                let send = &send;
                let state = &state;
                let available = &available;
                scope.spawn(move || {
                    loop {
                        let index = {
                            let mut dispatch = available
                                .wait_while(state.lock().unwrap(), |dispatch| {
                                    dispatch.next < self.jobs.len()
                                        && dispatch.active >= dispatch.limit
                                })
                                .unwrap();
                            if dispatch.next == self.jobs.len() {
                                break;
                            }
                            let index = dispatch.next;
                            dispatch.next += 1;
                            dispatch.active += 1;
                            index
                        };
                        let log = crate::logs::create(self.logs, "conversion")
                            .map_err(|err| {
                                crate::logs::app(format!("Cannot create conversion log: {err}"))
                            })
                            .ok();
                        let record = |line: &str| {
                            if let Some(file) = &log {
                                crate::logs::line(file, line);
                            }
                        };
                        record(&format!(
                            "EA Media Tools {} | {} -> {}",
                            env!("CARGO_PKG_VERSION"),
                            self.jobs[index].source.display(),
                            self.jobs[index].output.display()
                        ));
                        let result = if self.cancel[index].load(Ordering::Relaxed) {
                            Err("Cancelled".into())
                        } else {
                            encode::run(
                                &self.jobs[index],
                                self.ffmpeg,
                                self.gain,
                                self.captions,
                                &self.cancel[index],
                                |event| {
                                    match &event {
                                        Event::Message(line) => record(line),
                                        Event::Detail(line) => {
                                            record(line);
                                            return;
                                        }
                                        Event::Throughput(fps) => record(&format!("{fps:.1} fps")),
                                        Event::Progress(progress) => {
                                            record(&format!("{:.1}%", progress * 100.0))
                                        }
                                        Event::Bitrate(rate) => record(rate),
                                    }
                                    if adaptive && let Event::Throughput(fps) = &event {
                                        let mut dispatch = state.lock().unwrap();
                                        if !dispatch.measured {
                                            dispatch.sample.0 += fps;
                                            dispatch.sample.1 += 1;
                                            if dispatch.started.elapsed() >= Duration::from_secs(10)
                                            {
                                                set_limit(&mut dispatch, self.minimum_fps, threads);
                                                available.notify_all();
                                            }
                                        }
                                    }
                                    send(Update::Progress(index, event));
                                },
                            )
                        };
                        match &result {
                            Ok(()) => record("Completed"),
                            Err(err) => record(&format!("Failed: {err}")),
                        }
                        send(Update::Finished(index, result));
                        let mut dispatch = state.lock().unwrap();
                        dispatch.active -= 1;
                        if adaptive && !dispatch.measured && dispatch.sample.1 > 0 {
                            set_limit(&mut dispatch, self.minimum_fps, threads);
                        }
                        available.notify_all();
                    }
                });
            }
        });
    }
}

fn set_limit(dispatch: &mut Dispatch, minimum_fps: f64, maximum: usize) {
    let average = dispatch.sample.0 / dispatch.sample.1 as f64;
    dispatch.limit = ((average / minimum_fps).floor() as usize).clamp(1, maximum);
    dispatch.measured = true;
}
