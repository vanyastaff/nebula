//! Questions that waiting runs ask people: list, read, answer.
//!
//! The rules (who may answer, what an answer has to be) are in
//! [`nebula_engine::QuestionService`]; the handlers say who asks and translate.

pub mod dto;
pub mod handler;
