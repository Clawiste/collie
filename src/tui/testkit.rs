use super::{Land, Log, LogLoad, Results};
use serde_json::Value;
use std::collections::VecDeque;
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

pub(super) fn asked(age: Duration) -> Instant {
    Instant::now().checked_sub(age).expect("the machine has been up for longer")
}
