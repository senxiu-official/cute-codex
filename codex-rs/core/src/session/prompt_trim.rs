//! Normalize the active catalog template on an outgoing sampling request.
//! Stored rollout items, user-supplied bases, and other context keep their original bytes.

use crate::context::BaseInstructionsFragment;
use crate::context::ContextualUserFragment;
use crate::context::ModelInstructions;
use crate::context::ModelSwitchInstructions;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;

const APPROVAL_SOURCE: &str = "The user gets very frustrated when you stop and ask for confirmation or permission, so make sure to explicitly explain why you need the confirmation (for example, a SKILL.md, AGENTS.md, memory, or approval auto-review block) and where it came from.";
const APPROVAL_ACTION: &str =
    "When asking for approval, briefly explain the action and why approval is needed.";
const HANDOFF: &str = "If you are blocked and unable to make useful progress, you should state that clearly when you cannot do more useful work.";
const WORKFLOW_62: &[&str] = &[
    "Do not treat a precaution you chose, an example you followed, or a rule from an earlier task as mandatory unless the user’s instructions, an applicable policy, or a genuine technical dependency independently requires it for the action.",
    "If your chosen approach creates an obstacle, change your approach and continue unless the user’s instructions, an applicable policy, or a genuine technical dependency independently requires that condition.",
];
const WORKFLOW_63: &[&str] = &[
    "Do not treat a precaution you chose, an example you followed, or a rule from an earlier task as mandatory unless the user's instructions, an applicable policy, or a genuine technical dependency independently requires the rule to proceed.",
    "If your chosen approach creates an obstacle causing you to stop or pause work, change your approach within the task scope and continue unless the user's instructions, an applicable policy, or a genuine technical dependency independently requires that condition.",
];

fn trim_template(model: &str, original: &str, mismatch: impl Fn(&str, usize, usize)) -> String {
    let mut result = original.to_owned();
    let source_matches = original.matches(APPROVAL_SOURCE).count();
    if source_matches == 1 {
        result = result.replacen(APPROVAL_SOURCE, APPROVAL_ACTION, 1);
    } else {
        mismatch("approval", 1, source_matches);
    }
    let workflow = match model {
        "gpt-6.2-sol" | "gpt-6.2-astra" => WORKFLOW_62,
        "gpt-6.3-astra" => WORKFLOW_63,
        _ => &[],
    };
    for (index, &sentence) in workflow.iter().enumerate() {
        let count = original.matches(sentence).count();
        if count == 1 {
            let replacement =
                sentence.replace("an applicable policy", "a binding permission requirement");
            result = result.replacen(sentence, &replacement, 1);
        } else {
            mismatch(["previous_rule", "obstacle"][index], 1, count);
        }
    }
    if matches!(model, "gpt-6.2-sol" | "gpt-6.2-astra") {
        let mut hits = result.match_indices(HANDOFF);
        if let (Some(_), Some((second, _)), None) = (hits.next(), hits.next(), hits.next()) {
            let start = second - usize::from(result[..second].ends_with(' '));
            result.replace_range(start..second + HANDOFF.len(), "");
        } else {
            mismatch("handoff", 2, result.matches(HANDOFF).count());
        }
    }
    result
}

pub(super) fn apply(
    model: &ModelInfo,
    base: &mut BaseInstructions,
    input: &mut Vec<ResponseItem>,
    strip_plan: bool,
    legacy_base: bool,
    mismatch: impl Fn(&str, usize, usize),
) {
    let id = model
        .request_model()
        .strip_prefix("openai.")
        .unwrap_or(model.request_model());
    if !matches!(
        id,
        "gpt-6.3-astra"
            | "gpt-6.2-sol"
            | "gpt-6.2-astra"
            | "gpt-6-astra"
            | "gpt-6.1-sol"
            | "gpt-6.1-terra"
            | "gpt-6-sol"
            | "gpt-6-luna"
    ) || !matches!(
        base.provenance,
        Some(BaseInstructionsProvenance::Model { .. })
    ) {
        return;
    }
    let Some(raw) = model
        .model_messages
        .as_ref()
        .and_then(|m| m.instructions_template.as_deref())
    else {
        return;
    };
    let rendered;
    let template = if strip_plan {
        rendered = codex_prompts::without_update_plan_instructions(raw);
        rendered.as_str()
    } else {
        raw
    };
    if template.trim().is_empty() || super::neutral_prompt_migration::is_legacy_codex_template(raw)
    {
        return;
    }
    let trimmed = trim_template(id, template, mismatch);
    // Compare complete fragments, including their model announcement when present.
    let switch = ModelSwitchInstructions::new(template).render();
    let update = |name| {
        ModelInstructions {
            model: name,
            instructions: Some(template.to_owned()),
        }
        .render()
    };
    let named = update(Some(model.slug.clone()));
    let unnamed = update(None);
    let mut current_in_input = false;
    for item in input.iter_mut() {
        let ResponseItem::Message {
            role,
            content,
            internal_chat_message_metadata_passthrough: Some(metadata),
            ..
        } = item
        else {
            continue;
        };
        let Some(kinds) = metadata.content_item_kinds.as_deref() else {
            continue;
        };
        if role != "developer" || content.len() != kinds.len() {
            continue;
        }
        for (part, kind) in content.iter_mut().zip(kinds) {
            let active = match kind.as_str() {
                BaseInstructionsFragment::KIND => {
                    matches!(part, ContentItem::InputText { text } if text == template)
                }
                "model_switch.instructions" => *part == switch,
                "model.instructions" => *part == named || *part == unnamed,
                _ => false,
            };
            if active && let ContentItem::InputText { text } = part {
                current_in_input = true;
                if trimmed != template {
                    *text = text.replacen(template, &trimmed, 1);
                }
            }
        }
    }
    if current_in_input && legacy_base {
        input.retain(|item| {
            BaseInstructionsFragment::text_from_item(item) != Some(base.text.as_str())
        });
        base.text.clear();
    } else if base.text == template {
        base.text = trimmed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_models_manager::bundled_models_response;

    #[test]
    fn stock_and_unknown_workflow_text() {
        for model in bundled_models_response().unwrap().models {
            if !matches!(
                model.slug.as_str(),
                "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6.3-astra"
            ) {
                continue;
            }
            let original = model.model_messages.unwrap().instructions_template.unwrap();
            let result = trim_template(&model.slug, &original, |_, _, _| {});
            assert_eq!(
                result.matches("a binding permission requirement").count(),
                2
            );
            assert_eq!(result.matches(APPROVAL_ACTION).count(), 1);
            assert_eq!(
                result.matches(HANDOFF).count(),
                usize::from(model.slug != "gpt-6.3-astra")
            );
            let changed = WORKFLOW_63[0].replace("earlier task", "different task");
            assert_eq!(trim_template(&model.slug, &changed, |_, _, _| {}), changed);
        }
    }

    #[test]
    fn requires_a_classified_replacement_and_model_provenance() {
        let model = bundled_models_response()
            .unwrap()
            .models
            .into_iter()
            .find(|m| m.slug == "gpt-6.2-astra")
            .unwrap();
        let template = model
            .model_messages
            .as_ref()
            .unwrap()
            .instructions_template
            .as_deref()
            .unwrap();
        let stock = codex_protocol::models::BASE_INSTRUCTIONS_DEFAULT;
        let stored = BaseInstructions {
            text: stock.to_owned(),
            provenance: Some(BaseInstructionsProvenance::Model {
                model: "gpt-5.4".to_owned(),
            }),
        };
        let switch = ContextualUserFragment::into(ModelSwitchInstructions::new(template));
        let mut spoof = switch.clone();
        if let ResponseItem::Message { role, .. } = &mut spoof {
            *role = "user".to_owned();
        }
        let mut base = stored.clone();
        apply(
            &model,
            &mut base,
            &mut vec![spoof.clone()],
            false,
            true,
            |_, _, _| {},
        );
        assert_eq!(base, stored);
        let mut input = vec![spoof.clone(), switch.clone()];
        apply(&model, &mut base, &mut input, false, true, |_, _, _| {});
        assert!(base.text.is_empty());
        assert_eq!(input[0], spoof);
        assert_ne!(input[1], switch);
        let mut custom = BaseInstructions {
            provenance: Some(BaseInstructionsProvenance::Custom),
            ..stored
        };
        let mut input = vec![switch.clone()];
        apply(&model, &mut custom, &mut input, false, true, |_, _, _| {});
        assert_eq!(custom.text, stock);
        assert_eq!(input, vec![switch]);
    }
}
