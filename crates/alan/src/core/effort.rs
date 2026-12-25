//! What `/effort` answers.

use llm::ReasoningEffort;
use providers::ReasoningSupport;

/// Confirm the chosen level, and say so when the model gets another one.
/// `support` is `None` for a model whose catalog does not describe it.
pub fn effort_message(wanted: ReasoningEffort, support: Option<&ReasoningSupport>) -> String {
    let confirmed = format!("reasoning effort set to {wanted}");
    let Some(support) = support else {
        return confirmed;
    };
    match support.resolve(wanted) {
        Some(level) if level == wanted => confirmed,
        Some(level) if wanted == ReasoningEffort::None => {
            format!("{confirmed}, but this model can't turn reasoning off, so it gets {level}")
        }
        Some(level) => {
            format!("{confirmed}, but this model doesn't offer it, so it gets {level}")
        }
        None => {
            format!("{confirmed}, but this model can't turn reasoning off, so it uses its default")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn support(efforts: &[ReasoningEffort], mandatory: bool) -> ReasoningSupport {
        ReasoningSupport {
            efforts: efforts.to_vec(),
            mandatory,
        }
    }

    #[test]
    fn an_accepted_or_unknown_level_is_just_confirmed() {
        let open = support(&[ReasoningEffort::High, ReasoningEffort::None], false);

        for (effort, support) in [
            (ReasoningEffort::High, Some(&open)),
            (ReasoningEffort::None, Some(&open)),
            (ReasoningEffort::Max, None),
        ] {
            assert_eq!(
                effort_message(effort, support),
                format!("reasoning effort set to {effort}")
            );
        }
    }

    #[test]
    fn a_model_that_always_reasons_says_so() {
        let listed = support(&[ReasoningEffort::High, ReasoningEffort::Low], true);
        assert_eq!(
            effort_message(ReasoningEffort::None, Some(&listed)),
            "reasoning effort set to none, but this model can't turn reasoning off, so it gets low"
        );

        let unlisted = support(&[], true);
        assert_eq!(
            effort_message(ReasoningEffort::None, Some(&unlisted)),
            "reasoning effort set to none, but this model can't turn reasoning off, so it uses its default"
        );
    }

    #[test]
    fn a_level_the_model_lacks_names_the_one_it_gets() {
        let support = support(&[ReasoningEffort::High, ReasoningEffort::Low], false);
        assert_eq!(
            effort_message(ReasoningEffort::Max, Some(&support)),
            "reasoning effort set to max, but this model doesn't offer it, so it gets high"
        );
    }
}
