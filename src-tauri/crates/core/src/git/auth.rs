//! Who may be asked for credentials.
//!
//! Credentials stay between Git, the SSH agent and the user's configured credential and askpass
//! tools. Terminal prompting alone does not disable askpass or credential-manager dialogs, so every
//! background operation runs in silent mode. Only explicit user network work may invoke the
//! configured native tools. Custom credential helpers are programs and must respect their own
//! non-interactive configuration.

use super::environment::Environment;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthPolicy {
    /// Never show a prompt. This is the default for every read and all background work.
    #[default]
    Silent,
    /// The user started this network operation: installed helpers may ask.
    Prompt,
}

pub fn apply_authentication_policy(environment: &mut Environment, policy: AuthPolicy) {
    environment.set("GIT_TERMINAL_PROMPT", "0");
    environment.set("GCM_TRACE_SECRETS", "0");
    environment.set("GIT_TRACE_REDACT", "1");
    match policy {
        AuthPolicy::Silent => {
            // A non-empty override also masks core.askPass. `false` is supplied by Git's shell
            // environment; an unavailable executable fails closed and terminal prompting is still
            // disabled.
            environment.set("GIT_ASKPASS", "false");
            environment.set("SSH_ASKPASS", "false");
            environment.set("SSH_ASKPASS_REQUIRE", "never");
            environment.set("GCM_INTERACTIVE", "never");
            environment.set("GCM_GUI_PROMPT", "0");
            environment.set("GIT_CONFIG_COUNT", "1");
            environment.set("GIT_CONFIG_KEY_0", "credential.interactive");
            environment.set("GIT_CONFIG_VALUE_0", "false");
        }
        AuthPolicy::Prompt => {
            // The installed helper can be Wayland-native; OpenSSH otherwise insists on DISPLAY.
            if environment.is_set("SSH_ASKPASS") && !environment.is_set("SSH_ASKPASS_REQUIRE") {
                environment.set("SSH_ASKPASS_REQUIRE", "force");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompting_forces_an_installed_askpass_but_keeps_an_explicit_choice() {
        let mut environment = Environment::from_pairs([("SSH_ASKPASS", "/usr/libexec/askpass")]);
        apply_authentication_policy(&mut environment, AuthPolicy::Prompt);
        assert_eq!(environment.get("SSH_ASKPASS_REQUIRE").unwrap(), "force");
        assert_eq!(environment.get("SSH_ASKPASS").unwrap(), "/usr/libexec/askpass");
        assert!(!environment.contains("GIT_ASKPASS"));

        let mut explicit = Environment::from_pairs([
            ("SSH_ASKPASS", "/usr/libexec/askpass"),
            ("SSH_ASKPASS_REQUIRE", "prefer"),
        ]);
        apply_authentication_policy(&mut explicit, AuthPolicy::Prompt);
        assert_eq!(explicit.get("SSH_ASKPASS_REQUIRE").unwrap(), "prefer");
    }

    #[test]
    fn both_policies_keep_secrets_out_of_traces() {
        for policy in [AuthPolicy::Silent, AuthPolicy::Prompt] {
            let mut environment = Environment::new();
            apply_authentication_policy(&mut environment, policy);
            assert_eq!(environment.get("GIT_TERMINAL_PROMPT").unwrap(), "0");
            assert_eq!(environment.get("GCM_TRACE_SECRETS").unwrap(), "0");
            assert_eq!(environment.get("GIT_TRACE_REDACT").unwrap(), "1");
        }
    }
}
