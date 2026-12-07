//! Pure consensus algorithms: ranking, reviewer selection and weighting,
//! quality gate, agreement, revision gating, convergence, fallback selection
//! and verified synthesis (DESIGN §3–§5, §6.1).

pub mod agreement;
pub mod convergence;
pub mod effective_votes;
pub mod quality;
pub mod ranking;
pub mod reviewers;
pub mod revision;
pub mod selection;
pub mod synthesis;
pub mod weights;
