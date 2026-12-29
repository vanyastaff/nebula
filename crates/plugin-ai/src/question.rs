//! One question to a model as a recorded read.

use std::num::NonZeroU32;

use nebula_resource::{
    ErrorKind,
    call::{Cost, Effect, Operation, OperationCx, OperationError},
};
use nebula_schema::FormDesign;
use nebula_sdk::integration::resource::http::send;
use serde::{Deserialize, Serialize};

use crate::{
    answer::check,
    model::Model,
    wire::{self, Reply},
};

/// Attempts of one question while the service is busy or silent.
const MAX_ATTEMPTS: NonZeroU32 = NonZeroU32::new(3).unwrap();

/// Who said something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Speaker {
    Workflow,
    Model,
}

/// One message of the conversation.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Turn {
    pub(crate) speaker: Speaker,
    pub(crate) text: String,
}

/// What the model is asked, in no interface's own terms.
///
/// The model and its limits are not part of it: they belong to the resource, and
/// a recorded answer stays the answer when somebody changes them.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Question {
    pub(crate) system: String,
    pub(crate) turns: Vec<Turn>,
    /// What the answer has to fill in.
    pub(crate) form: FormDesign,
    /// Whether nobody asks again if the answer does not fit.
    pub(crate) last: bool,
}

impl Operation<Model> for Question {
    type Output = Reply;

    const KEY: &'static str = "model.ask";
    // The service keeps nothing of it, and what the run does next depends on the
    // answer. So a run that starts again takes the recorded one.
    const EFFECT: Effect = Effect::RecordedRead;

    fn max_attempts(&self) -> NonZeroU32 {
        MAX_ATTEMPTS
    }

    async fn run(self, cx: &mut OperationCx<'_, Model>) -> Result<Reply, OperationError> {
        // `OperationCx::call` does the same with a request that is known before
        // the connection is; this one takes the model's name from it.
        let mut previous: Option<OperationError> = None;
        loop {
            let attempt = match cx.attempt(Cost::ONE).await {
                Ok(attempt) => attempt,
                Err(refusal) => return Err(explained(previous, refusal)),
            };
            let settings = attempt.instance().settings.clone();
            let request = wire::request(&settings, &self)?;
            match send(attempt, &request).await {
                Ok(response) => {
                    let reply = wire::reply(settings.api, &response)?;
                    return match check(&self.form, &reply) {
                        Err(problem) if self.last => {
                            problem.log();
                            Err(wire::no_answer(
                                "the model was asked three times and none of its answers fits the fields",
                            ))
                        },
                        _ => Ok(reply),
                    };
                },
                Err(error) if may_pass(&error) && cx.attempts() < MAX_ATTEMPTS.get() => {
                    previous = Some(error);
                },
                Err(error) => return Err(error),
            }
        }
    }
}

/// Whether the service may answer the same question a moment later.
fn may_pass(error: &OperationError) -> bool {
    matches!(
        error.kind(),
        ErrorKind::Transient | ErrorKind::Exhausted { .. }
    )
}

/// A repeat that was not granted because the service is still busy says less than
/// the failure it was to repeat. Any other refusal is about the run itself.
fn explained(previous: Option<OperationError>, refusal: OperationError) -> OperationError {
    match previous {
        Some(error)
            if matches!(
                refusal.kind(),
                ErrorKind::Exhausted { .. } | ErrorKind::Backpressure
            ) =>
        {
            error
        },
        _ => refusal,
    }
}
