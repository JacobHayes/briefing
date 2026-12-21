//! One activation rule (the skill's discovery text), shared editorial advice, and
//! separate workflows: Pi blocks, while MCP and CLI return a link first.

use std::time::Duration;

pub fn skill_guidance() -> &'static str {
    include_str!("../skills/briefing/SKILL.md")
}

fn when_to_brief() -> &'static str {
    skill_guidance()
        .lines()
        .find_map(|line| line.strip_prefix("description: "))
        .expect("keep the skill description on one plain line")
}

const AUTHORING: &str = "Finish the research first, then present once. Lead with the recommendation or finding. Give each chunk one claim and its evidence, prerequisites first. Refresh prior decisions briefly. Use the tray for shared context and visuals only when clearer than prose.";
const QUESTIONS: &str = "Ask only for input you need. Put questions under the chunk they depend on; reserve top-level questions for the whole briefing. For choices, give 2-4 options with concrete tradeoffs, recommended first (recommended: true). Use multiSelect for independent choices. Omit options for free text.";
pub(crate) const FEEDBACK: &str = "Respond only to feedback, not with a recap. Act on notes, quoted comments and answers together. Unresolved is not approval; resolve prerequisites before asking again. Don't re-ask what comments answered.";

pub fn pi_guidance() -> Vec<&'static str> {
    vec![
        when_to_brief(),
        "Call brief_user once. Pi shows the link and waits for feedback. To recover an existing ID, tell the user to run /brief-result <id>.",
        AUTHORING,
        QUESTIONS,
        FEEDBACK,
    ]
}

pub fn mcp_guidance() -> String {
    format!(
        "{}\n{AUTHORING}\n{QUESTIONS}\n\nCall brief_user once. Show the exact structuredContent.url immediately, then call await_briefing with briefingId. \
         For recovery, await the existing ID directly. Wait for background completion without polling; retry on pending. \
         On cancelled, stop. On completed, read structuredContent.feedback. {FEEDBACK}",
        when_to_brief()
    )
}

const EXAMPLE: &str = r#"{
  "title": "Choosing a rollout",
  "goal": "Limit disruption",
  "chunks": [{
    "title": "Rollback",
    "mainPoint": "A staged rollout lets us stop after the first group.",
    "questions": [{
      "question": "Where should we start?",
      "options": [
        {"label": "Staff only", "recommended": true, "description": "Smallest impact if rollback fails."},
        {"label": "Pilot customers", "description": "Tests more real workflows."}
      ]
    }]
  }]
}"#;

pub fn cli_guidance() -> String {
    format!(
        r#"{}
{AUTHORING}
{QUESTIONS}

Save JSON like this (see `briefing schema` for optional fields and limits):
{EXAMPLE}

1. Run `briefing present <file> --json`. Show the user the exact `url` immediately.
2. Follow `instructions`: run `briefing await <briefingId> --json` unpiped, in the background if supported. Wait for completion; don't poll.
3. Read `status`, not just the exit code. On `pending` or interruption, await the same ID (`briefing status` lists briefings). On `cancelled`, stop. On `completed`, read `feedback`. {FEEDBACK}
"#,
        when_to_brief()
    )
}

/// The line an agent relays: the user may be on another machine and cannot see the agent's
/// terminal or tool output, so the link only reaches them if the agent repeats it.
pub fn show_link(url: &str) -> String {
    format!("Show the user this link: {url}")
}

/// `6 hours`, `14 days`, `90 minutes`.
pub(crate) fn human(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (n, unit) = if secs.is_multiple_of(86_400) {
        (secs / 86_400, "day")
    } else if secs.is_multiple_of(3600) {
        (secs / 3600, "hour")
    } else {
        (secs / 60, "minute")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_uses_the_largest_whole_unit() {
        assert_eq!(human(Duration::from_secs(6 * 3600)), "6 hours");
        assert_eq!(human(Duration::from_secs(14 * 86_400)), "14 days");
        assert_eq!(human(Duration::from_secs(90 * 60)), "90 minutes");
        assert_eq!(human(Duration::from_secs(60)), "1 minute");
    }

    #[test]
    fn cli_example_is_a_valid_briefing() {
        let example = serde_json::from_str(EXAMPLE).unwrap();
        crate::content::validate(&example).unwrap();
    }

    #[test]
    fn workflows_match_their_tools() {
        let pi = pi_guidance().join(" ");
        assert!(pi.contains("brief_user") && pi.contains("/brief-result") && !pi.contains("await_briefing"));
        let mcp = mcp_guidance();
        assert!(mcp.find("structuredContent.url").unwrap() < mcp.find("await_briefing").unwrap());
        let cli = cli_guidance();
        assert!(cli.find("briefing present").unwrap() < cli.find("briefing await").unwrap());
        assert!(!cli.contains("brief_user"));
    }
}
