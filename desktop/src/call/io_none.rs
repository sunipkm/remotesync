//! No sound, on systems without a [`Sound`] yet.

use super::super::devices::{Listed, Plan};
use super::{Captured, Open, Pull, Sound};

pub struct System;

struct Nothing;

impl Open for Nothing {
    fn microphone(&self) -> bool {
        false
    }
    fn speakers(&self) -> bool {
        false
    }
}

impl Sound for System {
    fn list(&self) -> Listed {
        Listed::default()
    }
    fn open(&self, _plan: &Plan, _captured: Captured, _pull: Pull) -> Box<dyn Open> {
        Box::new(Nothing)
    }
}
