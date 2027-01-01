//! TEST ONLY: shortens the time between syncs and before a patch is sent, for
//! `scripts/dev-net.sh start --fast`. For syncs, a minute becomes 1.5 seconds. Patches take a
//! little longer, so that there is time to see that they wait.

use std::time::Duration;

use crate::sync::Times;

pub const TIMES: Times = Times {
    first: Duration::from_secs(30),
    min: Duration::from_secs(30),
    max: Duration::from_secs(60),
    patch_min: Duration::from_secs(30),
    patch_max: Duration::from_secs(90),
    late_max: Duration::from_secs(60),
    announces_new: true,
};
