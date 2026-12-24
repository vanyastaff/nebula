//! What a row does when its service stops answering: its [`RecoveryGate`]
//! holds the calls back and lets one at a time try the service again.

pub mod gate;

pub use gate::{
    GateState, MAX_GATE_WAIT, RecoveryGate, RecoveryGateConfig, RecoveryTicket, TryBeginError,
};
