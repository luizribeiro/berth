//! What a backend on a platform can do, and why it cannot do the rest.

mod catalogue;
mod cpu;
mod facts;
mod granted;
mod needs;
mod offer;
mod rejection;
mod report;

pub use catalogue::{Cap, CapMeta, CapSet, known};
pub use cpu::{CommonCpu, CpuLabel};
pub use facts::{BackendId, CpuFacts, HostFacts, Limits, PlatformFacts};
pub use granted::{CapKey, Granted};
pub use needs::Needs;
pub use offer::{Offer, best_offer};
pub use rejection::{Need, Rejection, Rejections};
pub use report::{CapReport, Relaxation, Unavailability};
