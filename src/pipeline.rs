use std::{
    collections::{HashMap, VecDeque}, mem, panic::{AssertUnwindSafe, catch_unwind}, sync::{Arc, Condvar, Mutex, atomic::{AtomicBool, Ordering}, mpsc}, thread
};

use rayon::{ThreadPool, ThreadPoolBuilder};

use crate::{Error, Result};

pub(crate) fn thread_pool(threads: usize, name: &'static str) -> Result<ThreadPool> {
    ThreadPoolBuilder::new().num_threads(threads).thread_name(move |index| format!("{name}-{index}")).build()
        .map_err(|error| Error::InvalidConfiguration(error.to_string()))
}

pub(crate) struct Job<T> { pub key: usize, pub reservation: usize, pub payload: T }

pub(crate) struct PipelineLimits { pub memory: usize, pub active: usize }

type Message<T> = (usize, (usize, T));

enum Work<S> { Primary(usize), Stage((usize, usize, S)) }

pub(crate) enum Workers<'a> { Pool(&'a ThreadPool), Count(usize) }

struct State<S> { next: usize, min_key: usize, reserved: usize, active: usize, cancelled: bool, stage_jobs: VecDeque<(usize, usize, S)> }

struct Budget<S = ()> { limit: usize, max_active: usize, state: Mutex<State<S>>, wake: Condvar }

impl<S> Budget<S> {
    fn new(limit: usize, max_active: usize) -> Self {
        let state = State { next: 0, min_key: 0, reserved: 0, active: 0, cancelled: false, stage_jobs: VecDeque::new() };
        Self { limit, max_active, state: Mutex::new(state), wake: Condvar::new() }
    }

    fn next_work<T>(&self, jobs: &[Job<T>], wait_for_stage: bool) -> Option<Work<S>> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if state.cancelled { return None; }
            if let Some(job) = state.stage_jobs.pop_front() { return Some(Work::Stage(job)); }
            while state.next < jobs.len() && jobs[state.next].key < state.min_key { state.next += 1; }
            if state.next < jobs.len() {
                let reservation = jobs[state.next].reservation;
                if state.active < self.max_active && reservation <= self.limit.saturating_sub(state.reserved) {
                    let next = state.next;
                    state.next += 1;
                    state.reserved += reservation;
                    state.active += 1;
                    return Some(Work::Primary(next));
                }
            } else if !wait_for_stage { return None; }
            state = self.wake.wait(state).unwrap_or_else(|error| error.into_inner());
        }
    }

    fn push_stage(&self, key: usize, retained: usize, payload: S) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.cancelled { return Err(Error::InvalidConfiguration("parallel decoder stopped before staged work was submitted".into())); }
        state.stage_jobs.push_back((key, retained, payload));
        self.wake.notify_one();
        Ok(())
    }

    fn complete(&self, reservation: usize, retained: usize) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        debug_assert!(retained <= reservation);
        state.reserved = state.reserved.saturating_sub(reservation).saturating_add(retained.min(reservation));
        self.wake.notify_all();
    }

    fn retire(&self, retained: usize) { self.discard(0, retained, 1); }

    fn discard(&self, min_key: usize, retained: usize, count: usize) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.min_key = state.min_key.max(min_key);
        state.reserved = state.reserved.saturating_sub(retained);
        state.active = state.active.saturating_sub(count);
        self.wake.notify_all();
    }

    fn cancel(&self) {
        let dropped = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.cancelled = true;
            self.wake.notify_all();
            mem::take(&mut state.stage_jobs)
        };
        drop(dropped);
    }
}

struct CancelOnPanic<'a, S>(&'a Budget<S>);
impl<S> Drop for CancelOnPanic<'_, S> { fn drop(&mut self) { if thread::panicking() { self.0.cancel(); } } }

struct CancelOnDrop<'a, S>(&'a Budget<S>);
impl<S> Drop for CancelOnDrop<'_, S> { fn drop(&mut self) { self.0.cancel(); } }

fn recv_ordered<V>(
    key: usize, ready: &mut HashMap<usize, V>, receiver: &mpsc::Receiver<(usize, V)>, closed: &'static str, mut on_other: impl FnMut(usize, V) -> Option<V>
) -> Result<V> {
    if let Some(value) = ready.remove(&key) { return Ok(value); }
    loop {
        let (received_key, value) = receiver.recv().map_err(|_| Error::InvalidConfiguration(closed.into()))?;
        if received_key == key { return Ok(value); }
        if let Some(value) = on_other(received_key, value) { ready.insert(received_key, value); }
    }
}

fn execute_job<T, O, S>(
    index: usize, jobs: &[Job<T>], budget: &Budget<S>, sender: &mpsc::Sender<Message<O>>, execute: impl FnOnce(&T) -> O, retained_size: &impl Fn(&O) -> usize
) -> bool {
    let job = &jobs[index];
    let value = execute(&job.payload);
    let retained = retained_size(&value).min(job.reservation);
    budget.complete(job.reservation, retained);
    if sender.send((job.key, (retained, value))).is_ok() { true } else { budget.retire(retained); false }
}

pub(crate) struct OrderedResults<'a, T, S = ()> {
    receiver: mpsc::Receiver<Message<T>>, ready: HashMap<usize, (usize, T)>, min_key: usize, budget: &'a Budget<S>
}

impl<T, S> OrderedResults<'_, T, S> {
    /// The result for `key` and the memory it holds, once it arrives.
    fn receive(&mut self, key: usize) -> Result<(usize, T)> {
        let (min_key, budget) = (self.min_key, self.budget);
        recv_ordered(key, &mut self.ready, &self.receiver, "parallel decoder stopped early", |received_key, (retained, value)| {
            if received_key < min_key { budget.retire(retained); None } else { Some((retained, value)) }
        })
    }

    pub fn take(&mut self, key: usize) -> Result<T> {
        let (retained, value) = self.receive(key)?;
        self.budget.retire(retained);
        Ok(value)
    }

    pub fn discard_before(&mut self, key: usize) {
        if key <= self.min_key { return; }
        self.min_key = key;
        let (mut retired, mut dropped) = (0, 0);
        self.ready.retain(|&candidate, (retained, _)| {
            if candidate < key {
                retired += *retained;
                dropped += 1;
                false
            } else { true }
        });
        self.budget.discard(key, retired, dropped);
    }
}

pub(crate) fn run_ordered<T: Sync, S: Default, O: Send, R>(
    workers: Workers<'_>, jobs: &[Job<T>], limits: PipelineLimits, execute: impl Fn(&mut S, &T) -> O + Sync, retained_size: impl Fn(&O) -> usize + Sync,
    consume: impl FnOnce(&mut OrderedResults<'_, O>) -> Result<R>) -> Result<R> {
    if jobs.iter().any(|job| job.reservation > limits.memory) {
        return Err(Error::InvalidConfiguration("a parallel job reservation exceeds the memory limit".into()));
    }
    let budget = Budget::<()>::new(limits.memory, limits.active);
    let (sender, receiver) = mpsc::channel();
    let (budget_ref, execute_ref, retained_ref) = (&budget, &execute, &retained_size);
    let work_loop = &|tx: &mpsc::Sender<Message<O>>| {
        let _guard = CancelOnPanic(budget_ref);
        let mut state = S::default();
        while let Some(Work::Primary(index)) = budget_ref.next_work(jobs, false) {
            if !execute_job(index, jobs, budget_ref, tx, |payload| execute_ref(&mut state, payload), retained_ref) { return; }
        }
    };
    thread::scope(|scope| {
        let handles: Vec<_> = match workers {
            Workers::Pool(pool) => vec![scope.spawn(move || {
                pool.broadcast(|_| work_loop(&sender));
            })],
            Workers::Count(count) => {
                let handles = (0..count).map(|_| {
                    let tx = sender.clone();
                    scope.spawn(move || work_loop(&tx))
                }).collect();
                drop(sender);
                handles
            }
        };
        let result = {
            let _cancel = CancelOnDrop(&budget);
            let mut results = OrderedResults { receiver, ready: HashMap::new(), min_key: 0, budget: &budget };
            consume(&mut results)
        };
        for worker in handles { worker.join().map_err(|_| Error::InvalidConfiguration("parallel decoder worker panicked".into()))?; }
        result
    })
}

pub(crate) struct Lease { retained: usize }

pub(crate) struct StagedResults<'a, O, S, Q> { primary: OrderedResults<'a, O, S>, stage_receiver: mpsc::Receiver<(usize, Q)>, stage_ready: HashMap<usize, Q> }

impl<'a, O, S, Q> StagedResults<'a, O, S, Q> {
    pub fn take_primary(&mut self, key: usize) -> Result<(Lease, O)> { let (retained, value) = self.primary.receive(key)?; Ok((Lease { retained }, value)) }

    pub fn discard_before(&mut self, key: usize) { self.primary.discard_before(key); }

    pub fn retire(&self, lease: Lease) { self.primary.budget.retire(lease.retained); }

    pub fn submit(&self, key: usize, lease: Lease, payload: S) -> Result<()> { self.primary.budget.push_stage(key, lease.retained, payload) }

    pub fn take_stage(&mut self, key: usize) -> Result<Q> {
        recv_ordered(key, &mut self.stage_ready, &self.stage_receiver, "parallel staged worker stopped early", |_, value| Some(value))
    }
}

pub(crate) fn run_staged_ordered<T: Sync, O: Send, S: Send, Q: Send, R>(
    worker_count: usize, jobs: &[Job<T>], limits: PipelineLimits, execute: impl Fn(&T) -> O + Sync, retained_size: impl Fn(&O) -> usize + Sync,
    execute_stage: impl Fn(S) -> Q + Sync, consume: impl FnOnce(&mut StagedResults<'_, O, S, Q>) -> Result<R>) -> Result<R> {
    if jobs.iter().any(|job| job.reservation > limits.memory) {
        return Err(Error::InvalidConfiguration("a parallel job reservation exceeds the memory limit".into()));
    }
    let budget = Budget::<S>::new(limits.memory, limits.active);
    let (primary_sender, primary_receiver) = mpsc::channel();
    let (stage_result_sender, stage_receiver) = mpsc::channel();
    let (budget_ref, execute_ref, retained_ref, stage_ref) = (&budget, &execute, &retained_size, &execute_stage);
    thread::scope(|scope| {
        let workers: Vec<_> = (0..worker_count).map(|_| {
            let (primary_sender, stage_result_sender) = (primary_sender.clone(), stage_result_sender.clone());
            scope.spawn(move || {
                let _guard = CancelOnPanic(budget_ref);
                while let Some(work) = budget_ref.next_work(jobs, true) {
                    match work {
                        Work::Stage((key, retained, payload)) => {
                            let value = stage_ref(payload);
                            budget_ref.retire(retained);
                            if stage_result_sender.send((key, value)).is_err() { return; }
                        }
                        Work::Primary(index) => { if !execute_job(index, jobs, budget_ref, &primary_sender, execute_ref, retained_ref) { return; } }
                    }
                }
            })
        }).collect();
        drop((primary_sender, stage_result_sender));
        let result = {
            let _cancel = CancelOnDrop(&budget);
            let primary = OrderedResults { receiver: primary_receiver, ready: HashMap::new(), min_key: 0, budget: &budget };
            let mut results = StagedResults { primary, stage_receiver, stage_ready: HashMap::new() };
            consume(&mut results)
        };
        for worker in workers { worker.join().map_err(|_| Error::InvalidConfiguration("parallel decoder worker panicked".into()))?; }
        result
    })
}

type StreamingMessage<T> = (usize, thread::Result<T>);

/// A bounded, long-lived ordered worker pool for streaming producers.
///
/// Reservations cover both a job's owned input and its retained result until the coordinator consumes that result. This is deliberately conservative:
/// codecs can account for temporary worker allocations in the reservation too.
pub(crate) struct StreamingOrdered<T> {
    pool: ThreadPool, sender: mpsc::Sender<StreamingMessage<T>>, receiver: mpsc::Receiver<StreamingMessage<T>>, ready: HashMap<usize, thread::Result<T>>,
    next_submit: usize, next_take: usize, max_active: usize, cancelled: Arc<AtomicBool>
}

impl<T: Send + 'static> StreamingOrdered<T> {
    pub fn new(threads: usize, memory_limit: usize, reservation: usize, thread_name: &'static str) -> Result<Self> {
        if reservation > memory_limit { return Err(Error::InvalidConfiguration("a streaming job reservation exceeds the memory limit".into())); }
        let max_active = threads.max(1).min((memory_limit / reservation.max(1)).max(1));
        let pool = thread_pool(max_active, thread_name)?;
        let (sender, receiver) = mpsc::channel();
        Ok(Self { pool, sender, receiver, ready: HashMap::new(), next_submit: 0, next_take: 0, max_active, cancelled: Arc::new(AtomicBool::new(false)) })
    }

    pub fn can_submit(&self) -> bool { self.next_submit - self.next_take < self.max_active }

    pub fn submit(&mut self, job: impl FnOnce() -> T + Send + 'static) -> Result<()> {
        if !self.can_submit() { return Err(Error::InvalidConfiguration("streaming pipeline is full".into())); }
        let key = self.next_submit;
        self.next_submit += 1;
        let sender = self.sender.clone();
        let cancelled = Arc::clone(&self.cancelled);
        self.pool.spawn(move || {
            if cancelled.load(Ordering::Relaxed) { return; }
            let result = catch_unwind(AssertUnwindSafe(job));
            let _ = sender.send((key, result));
        });
        Ok(())
    }

    pub fn take_next(&mut self) -> Result<T> {
        if self.next_take >= self.next_submit { return Err(Error::InvalidConfiguration("streaming pipeline has no pending result".into())); }
        let result = recv_ordered(self.next_take, &mut self.ready, &self.receiver, "streaming worker stopped early", |_, value| Some(value))?;
        self.next_take += 1;
        result.map_err(|_| Error::InvalidConfiguration("streaming worker panicked".into()))
    }

    pub fn has_pending(&self) -> bool { self.next_take < self.next_submit }
}

impl<T> Drop for StreamingOrdered<T> { fn drop(&mut self) { self.cancelled.store(true, Ordering::Relaxed); } }
