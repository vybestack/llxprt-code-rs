pub(crate) fn bounded_tool_output(
    raw_text: &str,
    secrets: &[String],
    body_budget: usize,
    notice: &str,
) -> String {
    let scrubbed = crate::redact::scrub_secrets(raw_text, secrets);
    let text = crate::redact::truncate_utf8(scrubbed, body_budget);
    if notice.is_empty() {
        text
    } else {
        format!("{text}\n\n{notice}")
    }
}
