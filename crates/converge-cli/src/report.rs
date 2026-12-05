//! §9: how a failure leaves the process.
//!
//! Scripts read two things: the exit code from the §9 table and a machine-readable reason.
//! [`fail`] writes one JSON object to stderr and returns the code, so every command reports
//! a failure the same way and the table lives in one place (`ConvergeError::exit_code`).

use std::process::ExitCode;

use converge_core::models::ConvergeError;

/// §9: `{"error": {"message": …, "exit_code": …}}` on stderr, then the table's code.
pub fn fail(error: &ConvergeError) -> ExitCode {
    eprintln!("{}", envelope(error));
    ExitCode::from(error.exit_code().as_i32() as u8)
}

/// The failure reason as JSON, so the message and the code come from the same error.
fn envelope(error: &ConvergeError) -> serde_json::Value {
    serde_json::json!({
        "error": {
            "message": error.to_string(),
            "exit_code": error.exit_code().as_i32(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §14.1 test 32: the code is the §9 table's and the reason is JSON — the config
    /// failure is 2, the low-confidence pair is 4, a timeout 5.
    #[test]
    fn test32_the_failure_carries_the_table_code_and_json() {
        let config = envelope(&ConvergeError::Config("rule 24: no permits".into()));
        assert_eq!(config["error"]["exit_code"], 2);
        assert_eq!(
            config["error"]["message"],
            "config invalid: rule 24: no permits"
        );

        assert_eq!(envelope(&ConvergeError::Timeout)["error"]["exit_code"], 5);
        assert_eq!(envelope(&ConvergeError::Cancelled)["error"]["exit_code"], 7);
    }
}
