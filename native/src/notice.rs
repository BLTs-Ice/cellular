//! Preserve the error and busy codes used by the desktop translation catalogs.
use std::fmt;
#[derive(Debug, Clone)]
pub struct Notice {
    pub code: &'static str,
    pub args: Vec<String>,
}
impl Notice {
    pub fn new(code: &'static str, args: Vec<String>) -> Self {
        Self { code, args }
    }
}
impl std::error::Error for Notice {}
impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Keep the same translation keys and placeholders as the panels.
        static TEMPLATES: std::sync::LazyLock<std::collections::HashMap<&str, &str>> =
            std::sync::LazyLock::new(|| {
                let catalog: std::collections::HashMap<&str, &str> =
                    serde_json::from_str(include_str!("../messages.json"))
                        .expect("message catalog");
                catalog
                    .into_iter()
                    .map(|(key, text)| (key.split_once('.').unwrap().1, text))
                    .collect()
            });
        let template = match self.code {
            "" => "",
            "unexpected" => "%1",
            other => TEMPLATES
                .get(other)
                .copied()
                .unwrap_or("Mobile service unavailable"),
        };
        let mut text = template.to_owned();
        for (i, arg) in self.args.iter().enumerate() {
            text = text.replace(&format!("%{}", i + 1), arg);
        }
        f.write_str(&text)
    }
}
macro_rules! notice {
    ($code:expr $(,$arg:expr)* $(,)?)=>{crate::notice::Notice::new($code,vec![$($arg.to_string()),*])};
}
pub(crate) use notice;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codes_and_placeholders_match_panel_catalog() {
        let catalog: std::collections::HashMap<&str, &str> =
            serde_json::from_str(include_str!("../messages.json")).unwrap();
        assert!(catalog.len() > 35);
        for (key, text) in catalog {
            let (kind, code) = key.split_once('.').unwrap();
            assert!(matches!(kind, "busy" | "error") && text.is_ascii());
            assert_eq!(Notice::new(code, vec![]).to_string(), text);
        }
        let error = notice!("prepare_failed_retry", 3, 60);
        assert_eq!(error.args, ["3", "60"]);
        assert!(!error.to_string().contains('%'));
        assert!(error.to_string().contains("60 s"));
    }
}
