//! A teardown the release queue refuses still closes the instance of a
//! single-instance row before the next one may open.

use super::*;
use crate::{runtime::sole_instance::SoleInstance, topology::Bounded};

/// What each dropped device saw: whether its claim was still taken.
type Drops = Arc<Mutex<Vec<bool>>>;

/// Closes in `Drop`, as a serial port or a file handle does.
struct Device {
    turn: Arc<SoleInstance>,
    drops: Drops,
}

impl Drop for Device {
    fn drop(&mut self) {
        let claimed = self.turn.try_claim().is_none();
        self.drops.lock().unwrap().push(claimed);
    }
}

#[derive(Clone, Default)]
struct Port {
    /// Shares the claim of the row under test.
    turn: Arc<SoleInstance>,
    drops: Drops,
}

impl Port {
    fn device(&self) -> Device {
        Device {
            turn: Arc::clone(&self.turn),
            drops: Arc::clone(&self.drops),
        }
    }
}

impl crate::Component for Port {
    type Kind = crate::kind::Resource;
    type Config = PoolCfg;

    const KEY: &'static str = "refused-teardown-port";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("refused-teardown-port"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Port {
    type Instance = Device;
    type Topology = Bounded<Self>;

    async fn create(&self, _: &PoolCfg, _: &ResourceContext) -> Result<Device, Error> {
        Ok(self.device())
    }
}

crate::no_credential_slots!(Port);
impl crate::topology::bounded::BoundedProvider for Port {}

#[tokio::test]
async fn a_refused_teardown_drops_the_instance_before_its_claim() {
    let manager = crate::Manager::new();
    let port = Port::default();
    manager
        .register(crate::RegistrationSpec {
            resource: port.clone(),
            config: PoolCfg,
            scope: crate::ScopeLevel::Global,
            slot_identity: crate::SlotIdentity::Unbound,
            topology: Bounded::exclusive(),
            recovery_gate: None,
            rate_limit: None,
        })
        .unwrap();
    let managed = manager.lookup::<Port>(&crate::ScopeLevel::Global).unwrap();
    port.turn.inherit_from(&managed.sole_instance);
    managed.release_queue.close();

    let claim = managed.sole_instance.try_claim().unwrap();
    let refused = managed.queue_destroy((port.device(), claim), TeardownReason::Evicted);
    assert!(refused.is_err(), "a closed queue accepts nothing");
    drop(refused);
    assert_eq!(*port.drops.lock().unwrap(), [true]);

    let claim = managed.sole_instance.try_claim().unwrap();
    drop(EntryCreateGuard::new(
        port.device(),
        claim,
        Arc::clone(&managed),
        Arc::clone(&managed.release_queue),
    ));
    assert_eq!(*port.drops.lock().unwrap(), [true, true]);

    // Nobody is left who could close a dropped instance, so the row must not
    // wait for it.
    assert!(managed.sole_instance.try_claim().is_some());
}
