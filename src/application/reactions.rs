//! Turns events into actions according to the `[[on]]` rules.

use anyhow::{Context, Result};
use regex::Regex;

use super::config::OnRule;
use super::protocol::Event;

#[derive(Debug, PartialEq)]
pub enum Action {
    /// A mac-wdw command line, already split into arguments.
    Run(Vec<String>),
    /// A shell script plus environment.
    Exec { script: String, env: Vec<(String, String)> },
}

struct Compiled {
    rule: OnRule,
    regex: Option<Regex>,
}

#[derive(Default)]
pub struct Reactor {
    rules: Vec<Compiled>,
}

fn event_matches(pattern: &str, name: &str) -> bool {
    pattern == "*"
        || pattern == name
        || pattern.strip_suffix('*').is_some_and(|p| name.starts_with(p))
}

fn expand(template: &str, ev: &Event, caps: Option<&regex::Captures>, re: Option<&Regex>) -> String {
    let mut out = template.replace("{event}", &ev.name).replace("{payload}", &ev.payload);
    for (k, v) in &ev.data {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    if let (Some(caps), Some(re)) = (caps, re) {
        for i in 0..caps.len() {
            out = out.replace(&format!("{{{i}}}"), caps.get(i).map_or("", |m| m.as_str()));
        }
        for name in re.capture_names().flatten() {
            out = out.replace(&format!("{{{name}}}"), caps.name(name).map_or("", |m| m.as_str()));
        }
    }
    out
}

impl Reactor {
    pub fn new(rules: &[OnRule]) -> Result<Self> {
        let rules = rules
            .iter()
            .map(|r| {
                let regex = r
                    .pattern
                    .as_deref()
                    .map(Regex::new)
                    .transpose()
                    .with_context(|| format!("invalid `match` regex in [[on]] for '{}'", r.event))?;
                Ok(Compiled { rule: r.clone(), regex })
            })
            .collect::<Result<_>>()?;
        Ok(Self { rules })
    }

    pub fn react(&self, ev: &Event) -> Vec<Action> {
        let mut actions = vec![];
        for c in &self.rules {
            if !event_matches(&c.rule.event, &ev.name) {
                continue;
            }
            let caps = match &c.regex {
                Some(re) => match re.captures(&ev.payload) {
                    Some(caps) => Some(caps),
                    None => continue,
                },
                None => None,
            };
            let re = c.regex.as_ref();
            for line in &c.rule.run {
                let line = expand(line, ev, caps.as_ref(), re);
                match split_args(&line) {
                    Ok(args) if !args.is_empty() => actions.push(Action::Run(args)),
                    Ok(_) => {}
                    Err(e) => log::warn!("bad `run` line '{line}': {e}"),
                }
            }
            if let Some(script) = &c.rule.exec {
                let mut env = vec![
                    ("MAC_WDW_EVENT".to_string(), ev.name.clone()),
                    ("MAC_WDW_PAYLOAD".to_string(), ev.payload.clone()),
                ];
                for (k, v) in &ev.data {
                    env.push((format!("MAC_WDW_{}", k.to_ascii_uppercase()), v.clone()));
                }
                if let (Some(caps), Some(_)) = (&caps, re) {
                    for i in 1..caps.len() {
                        env.push((format!("MAC_WDW_{i}"), caps.get(i).map_or("", |m| m.as_str()).into()));
                    }
                }
                actions.push(Action::Exec { script: expand(script, ev, caps.as_ref(), re), env });
            }
        }
        actions
    }
}

/// Minimal shell-like splitter: whitespace separated, with '...' and "..." quoting.
pub fn split_args(s: &str) -> Result<Vec<String>, String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for ch in s.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(ch);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".into());
    }
    if started || !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_with_quotes() {
        assert_eq!(
            split_args(r#"move-to-workspace 2 --title "My doc" --app 'A B'"#).unwrap(),
            ["move-to-workspace", "2", "--title", "My doc", "--app", "A B"]
        );
    }

    #[test]
    fn captures_feed_commands() {
        let rule = OnRule {
            event: "sketchybar.*".into(),
            pattern: Some(r"^space\.(?P<n>\d+)$".into()),
            run: vec!["workspace {n}".into()],
            exec: Some("echo $MAC_WDW_1 {1}".into()),
        };
        let r = Reactor::new(&[rule]).unwrap();
        let a = r.react(&Event::new("sketchybar.click", "space.3"));
        assert_eq!(a[0], Action::Run(vec!["workspace".into(), "3".into()]));
        match &a[1] {
            Action::Exec { script, env } => {
                assert_eq!(script, "echo $MAC_WDW_1 3");
                assert!(env.contains(&("MAC_WDW_1".into(), "3".into())));
            }
            _ => panic!(),
        }
        assert!(r.react(&Event::new("sketchybar.click", "nope")).is_empty());
        assert!(r.react(&Event::new("other", "space.3")).is_empty());
    }
}
