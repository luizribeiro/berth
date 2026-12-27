//! `BERTH_FAILPOINTS=converge.after_create=abort` ends the converger there, as a crash would.
//! Without the feature `failpoints` this compiles to nothing.

#[cfg(feature = "failpoints")]
pub fn after_create() {
    let steps = std::env::var("BERTH_FAILPOINTS").unwrap_or_default();
    if steps
        .split(',')
        .any(|step| step == "converge.after_create=abort")
    {
        std::process::abort();
    }
}

#[cfg(not(feature = "failpoints"))]
pub fn after_create() {}
