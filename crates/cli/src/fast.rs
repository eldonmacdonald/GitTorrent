//! TEST ONLY: shortens the time between syncs, for `scripts/dev-net.sh start
//! --fast`. A minute becomes 1.5 seconds.

use std::time::Duration;

use crate::sync::Times;

pub const TIMES: Times = Times {
    first: Duration::from_secs(30),
    min: Duration::from_secs(30),
    max: Duration::from_secs(60),
    announces_new: true,
};
