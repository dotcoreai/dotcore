//! Shared validation of controlled test results at recording and assessment.

use std::time::Duration;

use dotcore_proto::dotcore::telemetry::record::v1::{
    CheckOutcome, QualificationCase, QualificationVerdict, RequestLoad, TimingSource,
};

pub(crate) fn valid_verdict(
    verdict: &QualificationVerdict,
    load: &RequestLoad,
    elapsed: Duration,
) -> bool {
    use QualificationCase::*;

    if load.started > 1
        || load.most_at_once != load.started
        || load.prompt_tokens.checked_add(load.completion_tokens)
            != Some(load.largest_context_tokens)
    {
        return false;
    }
    let case = verdict.case();
    let thinking = matches!(case, ThinkingOff | ThinkingOn);
    let checks = [
        (verdict.answer_match, case == Answer || thinking),
        (verdict.reasoning_separated, case == ThinkingOn),
        (verdict.thinking_control, thinking),
        (verdict.tool_parsed, case == Tool),
        (verdict.arguments_match, case == Tool),
        (verdict.expected_refusal, case == Refusal),
    ];
    for (raw, required) in checks {
        let Ok(check) = CheckOutcome::try_from(raw) else {
            return false;
        };
        if required == (check == CheckOutcome::Unspecified) {
            return false;
        }
        if required && matches!(check, CheckOutcome::Pass | CheckOutcome::Fail) {
            let consistent = if case == Refusal {
                if check == CheckOutcome::Pass {
                    load.rejected == 1
                } else {
                    load.succeeded == 1
                }
            } else {
                load.succeeded == 1
            };
            if !consistent {
                return false;
            }
        }
    }
    if case == Tool
        && verdict.tool_parsed() != CheckOutcome::Pass
        && matches!(
            verdict.arguments_match(),
            CheckOutcome::Pass | CheckOutcome::Fail
        )
    {
        return false;
    }
    match case {
        Unspecified => false,
        StreamWarmup | StreamOne | StreamTwo | StreamThree => {
            let Some(timing) = &verdict.timing else {
                return load.started == 1 && load.succeeded == 0;
            };
            let (Some(first), Some(finish), Some(remaining)) = (
                timing.first_content_us,
                timing.finish_us,
                timing.remaining_tokens,
            ) else {
                return false;
            };
            load.succeeded == 1
                && timing.source() == TimingSource::DirectCaller
                && first < finish
                && u128::from(finish) <= elapsed.as_micros()
                && (1..=99).contains(&remaining)
                && load.completion_tokens == u64::from(remaining) + 1
        }
        Answer | ThinkingOff | ThinkingOn | Tool | Refusal => verdict.timing.is_none(),
    }
}
