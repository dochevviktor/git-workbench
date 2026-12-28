//! Holding selected requests of the renderer, so that a test can look at the window while a
//! request is under way and then let it finish.
//!
//! A gate names channels and whether to hold a request before its handler runs or after it
//! answered. Nothing is held until the test pauses the gate; releasing lets every held request
//! continue. The handlers themselves are untouched: validation and the real work still happen.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::app::lock;

/// A test installs a few gates at most.
const MAX_GATES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Before,
    After,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GateRule {
    pub channel: String,
    pub phase: Phase,
}

#[derive(Default)]
struct Gate {
    rules: Vec<GateRule>,
    /// Present while the gate is paused. Requests wait for a permit that never comes; closing
    /// the semaphore lets all of them go.
    paused: Option<Arc<Semaphore>>,
    /// Requests that reached the gate since it was last paused.
    entered: u64,
}

#[derive(Default)]
pub struct Gates {
    gates: Mutex<HashMap<String, Gate>>,
}

impl Gates {
    pub fn install(&self, id: String, rules: Vec<GateRule>) -> Result<(), String> {
        let mut gates = lock(&self.gates);
        if gates.contains_key(&id) {
            return Err("a gate with this id is installed".to_owned());
        }
        if gates.len() >= MAX_GATES {
            return Err("too many gates are installed".to_owned());
        }
        gates.insert(
            id,
            Gate {
                rules,
                ..Gate::default()
            },
        );
        Ok(())
    }

    pub fn pause(&self, id: &str) -> Result<(), String> {
        let mut gates = lock(&self.gates);
        let gate = gates.get_mut(id).ok_or("no gate has this id")?;
        if gate.paused.is_some() {
            return Err("the gate is already paused".to_owned());
        }
        gate.entered = 0;
        gate.paused = Some(Arc::new(Semaphore::new(0)));
        Ok(())
    }

    /// Lets every held request continue. Releasing a gate that is not paused, or that is gone,
    /// does nothing.
    pub fn release(&self, id: &str) {
        if let Some(paused) = lock(&self.gates).get_mut(id).and_then(|gate| gate.paused.take()) {
            paused.close();
        }
    }

    pub fn entered(&self, id: &str) -> u64 {
        lock(&self.gates).get(id).map_or(0, |gate| gate.entered)
    }

    pub fn dispose(&self, id: &str) {
        if let Some(paused) = lock(&self.gates).remove(id).and_then(|gate| gate.paused) {
            paused.close();
        }
    }

    /// Releases and removes every gate.
    pub fn reset(&self) {
        for (_, gate) in lock(&self.gates).drain() {
            if let Some(paused) = gate.paused {
                paused.close();
            }
        }
    }

    /// Waits while a paused gate holds requests on `channel` in this phase.
    pub async fn hold(&self, channel: &str, phase: Phase) {
        let held: Vec<Arc<Semaphore>> = {
            let mut gates = lock(&self.gates);
            gates
                .values_mut()
                .filter(|gate| {
                    gate.rules
                        .iter()
                        .any(|rule| rule.phase == phase && rule.channel == channel)
                })
                .filter_map(|gate| {
                    let paused = gate.paused.clone()?;
                    gate.entered += 1;
                    Some(paused)
                })
                .collect()
        };
        for paused in held {
            // Never granted: this returns when the semaphore is closed.
            let _ = paused.acquire().await;
        }
    }
}

/// The hook of the `ipc` command.
pub async fn hold(channel: &str, phase: Phase) {
    super::control().gates.hold(channel, phase).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn rules(rules: &[(&str, Phase)]) -> Vec<GateRule> {
        rules
            .iter()
            .map(|(channel, phase)| GateRule {
                channel: (*channel).to_owned(),
                phase: *phase,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_gate_holds_its_channels_until_it_is_released() {
        let gates = Arc::new(Gates::default());
        gates
            .install("g".into(), rules(&[("repository:fetch", Phase::Before)]))
            .unwrap();

        // Installed but not paused: nothing waits and nothing is counted.
        gates.hold("repository:fetch", Phase::Before).await;
        assert_eq!(gates.entered("g"), 0);

        gates.pause("g").unwrap();
        assert_eq!(gates.pause("g"), Err("the gate is already paused".to_owned()));
        // Another channel and the other phase pass.
        gates.hold("repository:pull", Phase::Before).await;
        gates.hold("repository:fetch", Phase::After).await;
        assert_eq!(gates.entered("g"), 0);

        let held = {
            let gates = Arc::clone(&gates);
            tokio::spawn(async move { gates.hold("repository:fetch", Phase::Before).await })
        };
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!held.is_finished());
        assert_eq!(gates.entered("g"), 1);

        gates.release("g");
        held.await.unwrap();
        // Released: requests pass again, and pausing again starts a new count.
        gates.hold("repository:fetch", Phase::Before).await;
        gates.pause("g").unwrap();
        assert_eq!(gates.entered("g"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn disposing_or_resetting_lets_held_requests_go() {
        let gates = Arc::new(Gates::default());
        for id in ["a", "b"] {
            gates.install(id.into(), rules(&[("x", Phase::After)])).unwrap();
            gates.pause(id).unwrap();
        }
        assert!(gates.install("a".into(), Vec::new()).is_err());
        let held = {
            let gates = Arc::clone(&gates);
            tokio::spawn(async move { gates.hold("x", Phase::After).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!((gates.entered("a"), gates.entered("b")), (1, 1));

        gates.dispose("a");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!held.is_finished(), "the second gate still holds it");
        gates.reset();
        held.await.unwrap();
        assert_eq!(gates.entered("b"), 0);
        assert_eq!(gates.pause("b"), Err("no gate has this id".to_owned()));
        gates.release("missing");
    }
}
