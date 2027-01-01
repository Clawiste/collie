use super::{Action, App, Land, Log, LogLoad, Results};
use serde_json::Value;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// The log of run `id` as loaded, so that showing it asks no daemon for it.
pub(super) fn loaded_log(id: &str) -> Log {
    Log {
        id: id.into(),
        jumped: false,
        load: LogLoad::Loaded { end: 0, silent: false },
    }
}

pub(super) fn loading_log(id: &str, ask: u64, land: Land, age: Duration) -> Log {
    Log {
        id: id.into(),
        jumped: false,
        load: LogLoad::Loading {
            ask,
            since: asked(age),
            land,
            held: VecDeque::new(),
            again: false,
        },
    }
}

pub(super) fn loaded_results(results: Value) -> Results {
    Results::Loaded(Rc::new(results))
}

pub(super) fn loading_results(age: Duration) -> Results {
    Results::Loading {
        since: asked(age),
        former: None,
        why: None,
    }
}

/// Action number `ask`, made `age` ago, whose words are `method`'s: "lease.renew going",
/// "lease.renew done".
pub(super) fn action(ask: u64, method: &'static str, params: Value, age: Duration) -> Action {
    Action {
        ask,
        method,
        params,
        doing: format!("{method} going"),
        done: format!("{method} done"),
        since: asked(age),
        run_since: false,
    }
}

/// Whether `act` asks the daemon for `method`; in a unit test that panics, so `act` ends there.
pub(super) fn asks(app: &mut App, method: &str, act: impl FnOnce(&mut App)) -> bool {
    catch_unwind(AssertUnwindSafe(|| act(app))).is_err_and(|panicked| {
        panicked
            .downcast_ref::<String>()
            .is_some_and(|said| said.contains(&format!("a unit test sent `{method}`")))
    })
}

pub(super) fn asked(age: Duration) -> Instant {
    Instant::now().checked_sub(age).expect("the machine has been up for longer")
}
