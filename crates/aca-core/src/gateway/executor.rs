//! Bounded admission for cold starts and in-process plugin commands.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::serve::Call;
use crate::paths::Res;
use crate::plugin::tools;
use crate::tr;

pub(super) struct Limit {
    total: usize,
    per_session: usize,
    reserve: usize,
    active: Mutex<HashMap<String, usize>>,
    changed: Condvar,
}

pub(super) struct Permit<'a>(&'a Limit, &'a str);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut counts = self.0.active.lock().unwrap();
        let count = counts.get_mut(self.1).unwrap();
        *count -= 1;
        if *count == 0 {
            counts.remove(self.1);
        }
        self.0.changed.notify_all();
    }
}

impl Limit {
    pub fn new(total: usize, per_session: usize, reserve: usize) -> Self {
        Self { total, per_session, reserve, active: Mutex::new(HashMap::new()), changed: Condvar::new() }
    }

    pub fn acquire<'a>(&'a self, session: &'a str, cancelled: &AtomicBool) -> Res<Permit<'a>> {
        let start = Instant::now();
        let mut counts = self.active.lock().unwrap();
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(tr!("已取消", "cancelled"));
            }
            let mine = counts.get(session).copied().unwrap_or_default();
            let cap = if mine == 0 { self.total } else { self.total - self.reserve };
            if mine < self.per_session && counts.values().sum::<usize>() < cap {
                *counts.entry(session.to_string()).or_default() += 1;
                return Ok(Permit(self, session));
            }
            if start.elapsed() >= Duration::from_secs(30) {
                return Err(tr!("gateway 排队超时", "gateway queue timed out"));
            }
            counts = self.changed.wait_timeout(counts, Duration::from_millis(20)).unwrap().0;
        }
    }

    pub fn drain(&self) {
        let _ = self.changed.wait_timeout_while(self.active.lock().unwrap(), Duration::from_secs(2), |m| !m.is_empty()).unwrap();
    }
}

pub(super) fn run(call: &Call, params: &Value) {
    let start = Instant::now();
    let client = &call.client;
    let req = &call.req;
    let _permit = match call.gw.executor.acquire(&client.session, &req.cancelled) {
        Ok(p) => p,
        Err(err) => return req.result(tools::text(err, true)),
    };
    if !call.authorized() {
        return;
    }
    let invocation = tools::Invocation {
        configure: &|cmd| {
            let explicit: Vec<_> = cmd.get_envs().filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned()))).collect();
            cmd.env_clear().envs(super::pool::base()).envs(explicit);
            client.instance().apply(cmd, &client.backend);
            if client.session.is_empty() {
                client.backend.apply(cmd);
            }
        },
        authorized: &|| call.authorized(),
        cancelled: &req.cancelled,
    };
    let ctx = crate::plugin::agent_context_for(&client.session);
    match tools::execute(params, &ctx, Some(invocation)) {
        Ok(result) => {
            super::down::log_call("tools", call.tool(), &client.session, start.elapsed(), result["isError"] == false && !req.cancelled());
            req.result(result);
        }
        Err(message) => req.deny(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_slots_admit_new_sessions_and_queued_work_can_be_cancelled() {
        let limit = Limit::new(4, 3, 2);
        let cancel = AtomicBool::new(false);
        let _one = limit.acquire("a", &cancel).unwrap();
        let _two = limit.acquire("a", &cancel).unwrap();
        std::thread::scope(|scope| {
            let queued = scope.spawn(|| limit.acquire("a", &cancel));
            let _b = limit.acquire("b", &cancel).unwrap();
            let _c = limit.acquire("c", &cancel).unwrap();
            assert!(!queued.is_finished());
            cancel.store(true, Ordering::Release);
            assert!(queued.join().unwrap().is_err());
        });
    }
}
