//! Briefing input contract: the JSON the model authors for `brief_user`.
//!
//! Field names are camelCase on the wire so the schema matches the original Pi
//! extension and the browser page.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const MAX_CHUNKS: usize = 10;
pub const MAX_KEY_POINTS: usize = 8;
pub const MAX_REMEMBER: usize = 4;
pub const MAX_KEY_CONTEXT: usize = 6;
pub const MAX_OPEN_QUESTIONS: usize = 5;
pub const MAX_QUESTIONS: usize = 6;
pub const MAX_CHUNK_QUESTIONS: usize = 4;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 4;
pub const MAX_TRADEOFFS: usize = 4;
pub const MAX_PRESENTATION_BYTES: usize = 1024 * 1024;
pub const MAX_FENCED_SOURCE_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Chunk {
    /// Short descriptive title for this semantic chunk.
    pub title: String,
    /// One sentence explaining why this chunk matters to the user's goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// The single main claim or idea. Keep it concise and self-contained.
    pub main_point: String,
    /// Aim for 3-5 supporting points; use up to 8 only when keeping one semantic chunk coherent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 8))]
    pub key_points: Option<Vec<String>>,
    /// Optional supporting explanation. Use for focused, clear, substantive context that belongs on this section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// 1-4 memory anchors needed later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 4))]
    pub remember: Option<Vec<String>>,
    /// 0-4 questions that depend on this section, shown at the bottom of this card right under their context. Prefer these over top-level questions whenever a question refers to one section.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 4))]
    pub questions: Vec<Question>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionOption {
    /// Short option label.
    pub label: String,
    /// What this option means and when it fits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Concrete implications or tradeoffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 4))]
    pub tradeoffs: Option<Vec<String>>,
    /// Mark true only when recommending this option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
}

/// A question for the user. With options it is a choice (the user can still answer in their
/// own words instead); without options it is an open question. Answers are never required: a
/// question left unanswered comes back as `unresolved`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Question {
    /// The concrete question for the user.
    pub question: String,
    /// Only the context needed to answer it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// None for an open question, or 2-4 meaningfully distinct options with the recommended one first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 4))]
    pub options: Vec<QuestionOption>,
    /// Allow several options at once, for options that are independent rather than mutually exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_select: Option<bool>,
}

/// Optional Context panel content: stable context, running summary, and open questions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Tray {
    /// Stable context the user should not have to remember.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 6))]
    pub key_context: Option<Vec<String>>,
    /// Compact synthesis that remains visible throughout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_summary: Option<String>,
    /// Unresolved questions to keep visible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 5))]
    pub open_questions: Option<Vec<String>>,
}

/// A paced browser briefing: semantic chunks in dependency order, optional context panel, and questions. Every prose field accepts Markdown (GFM tables, fenced code with a language tag, ```mermaid fences for flows/architecture/state, ```vega-lite fences for charts, `![alt](path)` images and videos from an HTTPS URL; CLI, Pi and stdio MCP can also upload local PNG/JPEG/GIF/WebP/MP4/MOV/WebM files relative to the working directory or by absolute path; HTTP MCP requires HTTPS media URLs); use them only when they clarify. Link to earlier chunks as [text](#section-N), numbering from 1.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Briefing {
    /// Short title for the briefing.
    pub title: String,
    /// The user's current goal or the outcome this presentation supports.
    pub goal: String,
    /// 1-10 semantic chunks in the order the user should encounter them.
    #[schemars(length(min = 1, max = 10))]
    pub chunks: Vec<Chunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tray: Option<Tray>,
    /// 0-6 questions that span the whole briefing, shown on the final review screen. A question about one section belongs in that chunk's `questions` instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 6))]
    pub questions: Vec<Question>,
    /// Short heading for the final briefing screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_prompt: Option<String>,
}

/// Every problem found in a presentation, joined into one message so a caller can fix them all
/// in a single pass.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ValidationError(pub String);

/// The problems found so far; validation keeps going after the first.
#[derive(Default)]
struct Problems(Vec<String>);

impl Problems {
    fn push(&mut self, problem: String) {
        self.0.push(problem);
    }

    fn require_text(&mut self, text: &str, label: &str) {
        if text.trim().is_empty() {
            self.push(format!("{label} cannot be empty"));
        }
    }

    /// `Ok` when nothing was found; one problem reads on its own, several are counted.
    fn into_result(self) -> Result<(), ValidationError> {
        match self.0.as_slice() {
            [] => Ok(()),
            [one] => Err(ValidationError(one.clone())),
            many => Err(ValidationError(format!("{} problems: {}", many.len(), many.join("; ")))),
        }
    }
}

fn is_vega_lite_fence(language: &str) -> bool {
    matches!(language, "vega-lite" | "vegalite" | "vl")
}

fn text_fields(input: &Briefing) -> Vec<(String, &str)> {
    let mut fields: Vec<(String, &str)> = vec![("goal".into(), input.goal.as_str())];
    for (index, chunk) in input.chunks.iter().enumerate() {
        let prefix = format!("chunk {}", index + 1);
        if let Some(purpose) = &chunk.purpose {
            fields.push((format!("{prefix} purpose"), purpose));
        }
        fields.push((format!("{prefix} mainPoint"), &chunk.main_point));
        if let Some(details) = &chunk.details {
            fields.push((format!("{prefix} details"), details));
        }
        for (i, point) in chunk.key_points.iter().flatten().enumerate() {
            fields.push((format!("{prefix} keyPoint {}", i + 1), point));
        }
        for (i, item) in chunk.remember.iter().flatten().enumerate() {
            fields.push((format!("{prefix} remember {}", i + 1), item));
        }
        for (i, question) in chunk.questions.iter().enumerate() {
            question_fields(&mut fields, &format!("{prefix} question {}", i + 1), question);
        }
    }
    if let Some(tray) = &input.tray {
        for (i, item) in tray.key_context.iter().flatten().enumerate() {
            fields.push((format!("context keyContext {}", i + 1), item));
        }
        if let Some(summary) = &tray.running_summary {
            fields.push(("context runningSummary".into(), summary));
        }
        for (i, item) in tray.open_questions.iter().flatten().enumerate() {
            fields.push((format!("context openQuestion {}", i + 1), item));
        }
    }
    for (index, question) in input.questions.iter().enumerate() {
        question_fields(&mut fields, &format!("question {}", index + 1), question);
    }
    if let Some(prompt) = &input.completion_prompt {
        fields.push(("completionPrompt".into(), prompt));
    }
    fields
}

fn question_fields<'a>(fields: &mut Vec<(String, &'a str)>, prefix: &str, question: &'a Question) {
    if let Some(context) = &question.context {
        fields.push((format!("{prefix} context"), context));
    }
    for (oi, option) in question.options.iter().enumerate() {
        if let Some(description) = &option.description {
            fields.push((format!("{prefix} option {} description", oi + 1), description));
        }
        for (ti, tradeoff) in option.tradeoffs.iter().flatten().enumerate() {
            fields.push((format!("{prefix} option {} tradeoff {}", oi + 1, ti + 1), tradeoff));
        }
    }
}

/// Fenced code blocks found in a Markdown string: `(language, source)`.
pub fn fenced_code_blocks(markdown: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut current: Option<(String, String)> = None;
    for event in Parser::new_ext(markdown, Options::all()) {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match &kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_ascii_lowercase(),
                    CodeBlockKind::Indented => String::new(),
                };
                current = Some((language, String::new()));
            }
            Event::Text(text) => {
                if let Some((_, source)) = current.as_mut() {
                    source.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
            }
            _ => {}
        }
    }
    blocks
}

fn validate_rich_content(problems: &mut Problems, input: &Briefing) {
    for (label, value) in text_fields(input) {
        for (index, (language, source)) in fenced_code_blocks(value).iter().enumerate() {
            let block = index + 1;
            if source.len() > MAX_FENCED_SOURCE_BYTES {
                problems.push(format!("{label} code block {block} exceeds {}KB", MAX_FENCED_SOURCE_BYTES / 1024));
            } else if is_vega_lite_fence(language) {
                match serde_json::from_str::<serde_json::Value>(source) {
                    Err(error) => problems.push(format!("{label} Vega-Lite block {block} is not valid JSON: {error}")),
                    Ok(spec) if !spec.is_object() => {
                        problems.push(format!("{label} Vega-Lite block {block} must be a JSON object"))
                    }
                    Ok(_) => {}
                }
            }
        }
    }
}

fn validate_question(problems: &mut Problems, question: &Question, label: &str) {
    problems.require_text(&question.question, &format!("{label} text"));
    let count = question.options.len();
    if count != 0 && !(MIN_OPTIONS..=MAX_OPTIONS).contains(&count) {
        problems.push(format!("{label} needs no options or {MIN_OPTIONS}-{MAX_OPTIONS} options"));
    }
    let mut labels = std::collections::HashSet::new();
    for option in &question.options {
        problems.require_text(&option.label, &format!("{label} option label"));
        if !labels.insert(option.label.trim().to_lowercase()) {
            problems.push(format!("{label} has duplicate option: {}", option.label));
        }
        if option.tradeoffs.as_ref().map_or(0, Vec::len) > MAX_TRADEOFFS {
            problems.push(format!("{label} option {} has more than {MAX_TRADEOFFS} tradeoffs", option.label));
        }
    }
    let multi = question.multi_select == Some(true);
    if !multi && question.options.iter().filter(|o| o.recommended == Some(true)).count() > 1 {
        problems.push(format!("{label} has more than one recommended option"));
    }
}

/// Validate a presentation and return a normalized copy (trimmed title/goal). Reports every
/// problem at once rather than stopping at the first.
pub fn validate(input: &Briefing) -> Result<Briefing, ValidationError> {
    let serialized = serde_json::to_vec(input).map_err(|error| ValidationError(error.to_string()))?;
    if serialized.len() > MAX_PRESENTATION_BYTES {
        // Too big to be worth picking apart, and the size is what to fix first.
        return Err(ValidationError(format!("brief_user input exceeds {}KB", MAX_PRESENTATION_BYTES / 1024)));
    }
    let mut problems = Problems::default();
    problems.require_text(&input.title, "title");
    problems.require_text(&input.goal, "goal");
    if input.chunks.is_empty() || input.chunks.len() > MAX_CHUNKS {
        problems.push(format!("brief_user requires 1-{MAX_CHUNKS} chunks"));
    }

    for (index, chunk) in input.chunks.iter().enumerate() {
        let n = index + 1;
        problems.require_text(&chunk.title, &format!("chunk {n} title"));
        problems.require_text(&chunk.main_point, &format!("chunk {n} mainPoint"));
        for (len, max, what) in [
            (chunk.key_points.as_ref().map_or(0, Vec::len), MAX_KEY_POINTS, "keyPoints"),
            (chunk.remember.as_ref().map_or(0, Vec::len), MAX_REMEMBER, "remember anchors"),
            (chunk.questions.len(), MAX_CHUNK_QUESTIONS, "questions"),
        ] {
            if len > max {
                problems.push(format!("chunk {n} has more than {max} {what}"));
            }
        }
        for (i, question) in chunk.questions.iter().enumerate() {
            validate_question(&mut problems, question, &format!("chunk {n} question {}", i + 1));
        }
    }

    if let Some(tray) = &input.tray {
        for (len, max, what) in [
            (tray.key_context.as_ref().map_or(0, Vec::len), MAX_KEY_CONTEXT, "keyContext items"),
            (tray.open_questions.as_ref().map_or(0, Vec::len), MAX_OPEN_QUESTIONS, "openQuestions"),
        ] {
            if len > max {
                problems.push(format!("tray has more than {max} {what}"));
            }
        }
    }

    if input.questions.len() > MAX_QUESTIONS {
        problems.push(format!("brief_user supports at most {MAX_QUESTIONS} top-level questions"));
    }
    for (index, question) in input.questions.iter().enumerate() {
        validate_question(&mut problems, question, &format!("question {}", index + 1));
    }

    validate_rich_content(&mut problems, input);
    problems.into_result()?;

    let mut normalized = input.clone();
    normalized.title = input.title.trim().to_string();
    normalized.goal = input.goal.trim().to_string();
    Ok(normalized)
}

/// JSON Schema for `T` as a JSON value.
pub fn schema_value<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T)).expect("schema serializes")
}

/// JSON Schema for the `brief_user` tool input.
pub fn json_schema() -> serde_json::Value {
    schema_value::<Briefing>()
}

/// The bundled demo presentation.
pub fn demo() -> Briefing {
    serde_json::from_str(include_str!("../assets/demo.json")).expect("demo presentation is valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal() -> Briefing {
        Briefing {
            title: "T".into(),
            goal: "G".into(),
            chunks: vec![Chunk {
                title: "C".into(),
                purpose: None,
                main_point: "M".into(),
                key_points: None,
                details: None,
                remember: None,
                questions: vec![],
            }],
            tray: None,
            questions: vec![],
            completion_prompt: None,
        }
    }

    #[test]
    fn accepts_minimal_and_demo() {
        validate(&minimal()).unwrap();
        validate(&demo()).unwrap();
    }

    #[test]
    fn rejects_blank_title() {
        let mut p = minimal();
        p.title = "   ".into();
        assert!(validate(&p).unwrap_err().0.contains("title"));
    }

    #[test]
    fn validates_question_options() {
        let opt = |label: &str, rec: bool| QuestionOption {
            label: label.into(),
            description: None,
            tradeoffs: None,
            recommended: Some(rec),
        };
        let question = |options: Vec<QuestionOption>| Question {
            question: "Q".into(),
            context: None,
            options,
            multi_select: None,
        };
        let mut p = minimal();

        // Open questions (no options) and 2-4 options are both fine; one option is not.
        p.questions = vec![question(vec![]), question(vec![opt("A", true), opt("B", false)])];
        validate(&p).unwrap();
        p.questions = vec![question(vec![opt("A", true)])];
        assert!(validate(&p).unwrap_err().0.starts_with("question 1 "));

        p.questions = vec![question(vec![opt("A", false), opt("a", false)])];
        assert!(validate(&p).unwrap_err().0.contains("duplicate"));

        // Several recommendations only make sense when several options can be chosen.
        p.questions = vec![question(vec![opt("A", true), opt("B", true)])];
        assert!(validate(&p).unwrap_err().0.contains("recommended"));
        p.questions[0].multi_select = Some(true);
        validate(&p).unwrap();

        // Chunk questions get the same checks, labelled by their chunk, and a chunk holds several.
        let mut p = minimal();
        p.chunks[0].questions = vec![question(vec![]), Question { question: " ".into(), ..question(vec![]) }];
        assert!(validate(&p).unwrap_err().0.starts_with("chunk 1 question 2 text"));
        p.chunks[0].questions = vec![question(vec![]); 5];
        assert!(validate(&p).unwrap_err().0.contains("more than 4 questions"));
    }

    #[test]
    fn reports_every_problem_at_once() {
        let mut p = minimal();
        p.title = " ".into();
        p.chunks[0].main_point = " ".into();
        p.tray = Some(Tray {
            key_context: Some(vec!["x".into(); MAX_KEY_CONTEXT + 1]),
            running_summary: None,
            open_questions: None,
        });
        assert_eq!(
            validate(&p).unwrap_err().0,
            format!(
                "3 problems: title cannot be empty; chunk 1 mainPoint cannot be empty; tray has more than \
                 {MAX_KEY_CONTEXT} keyContext items"
            )
        );
    }

    #[test]
    fn validates_vega_lite_fences() {
        let mut p = minimal();
        p.chunks[0].details = Some("```vega-lite\n{not json\n```".into());
        assert!(validate(&p).unwrap_err().0.contains("Vega-Lite"));
        p.chunks[0].details = Some("```vl\n{\"mark\":\"bar\"}\n```\n\n```ts\nconst x = 1;\n```".into());
        validate(&p).unwrap();
        assert_eq!(fenced_code_blocks(p.chunks[0].details.as_ref().unwrap()).len(), 2);
    }

    #[test]
    fn schema_uses_camel_case_and_limits() {
        let schema = json_schema();
        let props = &schema["properties"];
        assert!(props.get("completionPrompt").is_some());
        assert_eq!(schema["properties"]["chunks"]["maxItems"], 10);
        assert_eq!(schema["required"].as_array().unwrap().len(), 3);
    }
}
