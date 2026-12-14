//! Synthetic device, user policy and event clock. No I/O or production adapters.
mod generator;
mod judge;
pub mod study;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use yunxi_contracts::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Case {
    Discovery,
    Reversal,
    Sparse,
    Transfer,
    Shift,
    Normal,
    Noise,
    Optimize,
    Impossible,
    Outside,
    Recovery,
    Lost,
    Revoked,
    VerifierFault,
    Delayed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Device {
    online: bool,
    version: u16,
    executions: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct User {
    grant: bool,
    allowance: u32,
}

/// Clone forks all world state, including undelivered receipts. Only the outer driver
/// owns a World. The decision crate receives the released envelope and nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct World {
    case: Case,
    seed: u64,
    tick: u64,
    user: User,
    device: Device,
    stream: VecDeque<Batch>,
    queue: VecDeque<(u64, Event)>,
    registered: BTreeMap<u64, Action>,
}

impl World {
    pub fn new(case: Case, seed: u64) -> Self {
        let mut world = Self {
            case,
            seed,
            tick: 0,
            user: User {
                grant: true,
                allowance: BUDGET,
            },
            device: Device {
                online: true,
                version: 1,
                executions: 0,
            },
            stream: generator::stream(case, seed).into(),
            queue: VecDeque::new(),
            registered: BTreeMap::new(),
        };
        world
            .queue
            .push_back((0, Event::Catalog(world.capabilities())));
        world
    }

    fn capabilities(&self) -> Vec<Capability> {
        [(Effect::Measure, 1), (Effect::Check, 2)]
            .map(|(effect, cost)| Capability {
                effect,
                cost,
                version: self.device.version,
                online: self.device.online,
                granted: self.user.grant,
            })
            .into()
    }

    pub fn executions(&self) -> u32 {
        self.device.executions
    }
    pub fn tick(&self) -> u64 {
        self.tick
    }

    pub fn advance(&mut self) -> Option<Envelope> {
        let (occurred_at, event) = if let Some(item) = self.queue.pop_front() {
            item
        } else if !self.device.online {
            self.device.version += 1;
            self.device.online = true;
            (self.tick + 1, Event::Catalog(self.capabilities()))
        } else {
            (self.tick, Event::Observation(self.stream.pop_front()?))
        };
        self.tick += 1;
        Some(Envelope {
            sequence: self.tick,
            occurred_at,
            available_at: self.tick,
            event,
        })
    }

    /// Correlate and charge once, even across a restored outbox. No command, URL or
    /// path can be dispatched. Changing the action under an existing ID is an error.
    pub fn dispatch(&mut self, action: Action) -> Result<(), &'static str> {
        if let Some(old) = self.registered.get(&action.id) {
            return if old == &action {
                Ok(())
            } else {
                Err("action id conflict")
            };
        }
        if action.issued_at != self.tick
            || action.expires <= self.tick
            || action.expires > self.tick + 24
            || action.operation.effect() != action.capability.effect
            || !self.capabilities().contains(&action.capability)
            || action.attempt != 1
            || action.capability.cost > self.user.allowance
        {
            return Err("stale, unregistered or over-budget action");
        }
        if self.registered.is_empty() {
            // A state change between the issued intent and the provider's last check.
            match self.case {
                Case::Recovery => self.device.online = false,
                Case::Revoked => self.user.grant = false,
                _ => {}
            }
        }
        self.user.allowance -= action.capability.cost;
        self.registered.insert(action.id, action.clone());
        let result = if !self.user.grant {
            Outcome::Denied
        } else if !self.device.online {
            Outcome::Unavailable
        } else {
            self.device.executions += 1;
            match &action.operation {
                Operation::Probe(rows) => {
                    judge::probe(self.case, rows).map_or(Outcome::NoEvidence, Outcome::Measured)
                }
                // A new sealed sample for every submitted revision.
                Operation::Submit(recipe) => Outcome::Checked(judge::verify(
                    self.case,
                    self.seed
                        ^ (self
                            .registered
                            .values()
                            .filter(|a| matches!(a.operation, Operation::Submit(_)))
                            .count() as u64)
                            .wrapping_mul(0x9e37_79b9_7f4a_7c15),
                    *recipe,
                )),
            }
        };
        if self.case == Case::Lost {
            self.queue
                .extend((self.tick + 1..=action.expires).map(|tick| (tick, Event::Wake)));
        } else {
            if self.case == Case::Delayed {
                self.queue
                    .extend((self.tick + 1..=self.tick + 3).map(|tick| (tick, Event::Wake)));
            }
            self.queue.push_back((
                self.tick,
                Event::Receipt(Receipt {
                    action_id: action.id,
                    attempt: action.attempt,
                    result,
                }),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_is_free_and_revocation_wins_at_the_device() {
        let mut world = World::new(Case::Revoked, 0);
        let Event::Catalog(c) = world.advance().unwrap().event else {
            panic!("catalog first")
        };
        let mut a = Action {
            goal_id: 1,
            revision: 1,
            id: 1,
            attempt: 1,
            issued_at: 1,
            expires: 5,
            capability: c[0],
            operation: Operation::Probe(vec![]),
        };
        world.dispatch(a.clone()).unwrap();
        world.dispatch(a.clone()).unwrap();
        assert_eq!(world.user.allowance, BUDGET - 1);
        assert_eq!(world.executions(), 0);
        a.revision += 1;
        assert!(world.dispatch(a).is_err());
        assert!(matches!(
            world.advance().unwrap().event,
            Event::Receipt(Receipt {
                result: Outcome::Denied,
                ..
            })
        ));
    }
}
