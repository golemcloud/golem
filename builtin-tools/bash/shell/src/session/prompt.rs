//! The prompt a session writes before it reads a line, when the user has not set `PS1`.
//!
//! It names the agent and the directory, as `Report("q3"):/data$ `. The agent's key is shown as
//! plain text: nothing in it is expanded, and the characters that act on a terminal are spelled
//! out, as `golem ssh` shows text that comes from an agent.

use std::path::Path;

/// Who the session's agent is, as the tool's environment names it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentIdentity {
    /// `GOLEM_AGENT_KEY`: the agent's key, such as `Report("q3")`, when it has one.
    pub key: Option<String>,
    /// `GOLEM_AGENT_TYPE`.
    pub agent_type: Option<String>,
    /// `GOLEM_AGENT_ID`: the bare agent ID.
    pub id: Option<String>,
}

/// The longest key a prompt shows whole; a longer one shows its first `KEY_LIMIT - 1` characters
/// and an ellipsis.
const KEY_LIMIT: usize = 64;

/// How many characters of the agent ID an agent without a key shows: the last ones, because the
/// first eight are the tag of its type, the same for every agent of the type.
const ID_SUFFIX: usize = 8;

impl AgentIdentity {
    /// The identity in the environment the tool was started with.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| var(name).filter(|value| !value.is_empty());
        Self {
            key: set("GOLEM_AGENT_KEY"),
            agent_type: set("GOLEM_AGENT_TYPE"),
            id: set("GOLEM_AGENT_ID"),
        }
    }

    /// The agent's part of the default prompt: its key, or its type and the end of its ID.
    fn label(&self) -> Option<String> {
        if let Some(key) = &self.key {
            return Some(shown(&shortened(key)));
        }
        let agent_type = self.agent_type.as_deref()?;
        Some(match &self.id {
            Some(id) => {
                let skip = id.chars().count().saturating_sub(ID_SUFFIX);
                let suffix: String = id.chars().skip(skip).collect();
                format!("{}[{}]", shown(agent_type), shown(&suffix))
            }
            None => shown(agent_type),
        })
    }
}

/// The default prompt: `LABEL:DIR$ `, or `DIR$ ` for a shell that knows no agent. `DIR` is the
/// directory as bash's `\w` shows it: `~` for `home` and what lies under it.
pub fn default_prompt(identity: &AgentIdentity, cwd: &Path, home: Option<&str>) -> String {
    let dir = cwd.display().to_string();
    let dir = match home.filter(|home| !home.is_empty() && *home != "/") {
        Some(home) if dir == home => "~".to_owned(),
        Some(home) => match dir.strip_prefix(home) {
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => dir,
        },
        None => dir,
    };
    let dir = shown(&dir);
    match identity.label() {
        Some(label) => format!("{label}:{dir}$ "),
        None => format!("{dir}$ "),
    }
}

fn shortened(key: &str) -> String {
    if key.chars().count() <= KEY_LIMIT {
        return key.to_owned();
    }
    let mut short: String = key.chars().take(KEY_LIMIT - 1).collect();
    short.push('…');
    short
}

/// Control characters in caret notation (`^[` for escape), and the characters that reorder or
/// hide the text around them as `\u{...}`, so no part of the text can act on the terminal.
fn shown(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            character if !acts_on_the_terminal(character) => safe.push(character),
            '\0'..='\x1f' => {
                safe.push('^');
                safe.push(char::from(character as u8 + 0x40));
            }
            '\x7f' => safe.push_str("^?"),
            character => safe.push_str(&format!("\\u{{{:x}}}", u32::from(character))),
        }
    }
    safe
}

/// Control characters, and the format characters that change the direction of text, hide it or
/// break the line. The joiners that scripts and emoji need are not among them.
fn acts_on_the_terminal(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}'
                | '\u{180e}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0001}'
                | '\u{e0020}'..='\u{e007f}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyed(key: &str) -> AgentIdentity {
        AgentIdentity {
            key: Some(key.to_owned()),
            agent_type: Some("Report".to_owned()),
            id: Some("1a2b3c4d-0000-8000-8000-00000000abcd".to_owned()),
        }
    }

    #[test]
    fn a_keyed_agent_shows_its_key_and_the_directory() {
        let prompt = default_prompt(&keyed(r#"Report("q3")"#), Path::new("/data"), None);
        assert_eq!(prompt, r#"Report("q3"):/data$ "#);
    }

    #[test]
    fn an_agent_without_a_key_shows_its_type_and_the_end_of_its_id() {
        let identity = AgentIdentity {
            key: None,
            ..keyed("")
        };
        assert_eq!(
            default_prompt(&identity, Path::new("/"), None),
            "Report[0000abcd]:/$ "
        );
    }

    #[test]
    fn the_home_directory_is_shown_as_a_tilde() {
        let identity = keyed("a");
        assert_eq!(
            default_prompt(&identity, Path::new("/home/x"), Some("/home/x")),
            "a:~$ "
        );
        assert_eq!(
            default_prompt(&identity, Path::new("/home/x/src"), Some("/home/x")),
            "a:~/src$ "
        );
        assert_eq!(
            default_prompt(&identity, Path::new("/home/xy"), Some("/home/x")),
            "a:/home/xy$ "
        );
    }

    #[test]
    fn an_odd_key_is_shown_on_one_line_unexpanded_and_shortened() {
        let mut key = String::from("K(\"it's\\\n$(id)`id`\x1b[2J\u{202e}");
        while key.chars().count() < 200 {
            key.push('x');
        }
        let prompt = default_prompt(&keyed(&key), Path::new("/"), None);
        let shown_key: String = key.chars().take(63).collect();
        assert_eq!(prompt, format!("{}…:/$ ", shown(&shown_key)));
        assert!(!prompt.contains('\n') && !prompt.contains('\x1b'));
        assert!(prompt.starts_with("K(\"it's\\^J$(id)`id`^[[2J\\u{202e}"));
    }

    #[test]
    fn a_key_of_exactly_the_limit_is_shown_whole() {
        let key = "k".repeat(KEY_LIMIT);
        assert_eq!(
            default_prompt(&keyed(&key), Path::new("/"), None),
            format!("{key}:/$ ")
        );
        let longer = "k".repeat(KEY_LIMIT + 1);
        assert_eq!(
            default_prompt(&keyed(&longer), Path::new("/"), None),
            format!("{}…:/$ ", "k".repeat(KEY_LIMIT - 1))
        );
    }

    #[test]
    fn joiners_stay_and_control_characters_are_spelled_out() {
        assert_eq!(shown("👩\u{200d}💻"), "👩\u{200d}💻");
        assert_eq!(shown("a\rb\tc\x7f"), "a^Mb^Ic^?");
        assert_eq!(shown("a\u{9b}2J"), "a\\u{9b}2J");
    }
}
