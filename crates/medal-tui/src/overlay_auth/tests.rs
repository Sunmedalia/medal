use super::*;

#[test]
fn provider_form_state_debug_redacts_api_key() {
    let secret = "sk-ant-super-secret-token-987654321";
    let item = ProviderAuthItem {
        provider_id: "anthropic".to_owned(),
        display_name: "Anthropic".to_owned(),
        default_env_var: "ANTHROPIC_API_KEY".to_owned(),
        default_base_url: Some("https://api.anthropic.com".to_owned()),
        protocol: WireProtocol::AnthropicMessages,
        is_active: true,
        status_label: String::new(),
        has_saved_key: false,
        has_env_key: false,
        saved_base_url: None,
        is_custom_entry: false,
    };
    let mut form = ProviderFormState::from_item(&item);
    form.api_key = secret.to_owned();

    let dbg = format!("{form:?}");
    assert!(dbg.contains("<redacted>"), "{dbg}");
    assert!(!dbg.contains(secret), "raw secret leaked in Debug: {dbg}");
}
