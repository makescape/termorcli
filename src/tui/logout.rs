//! Sign-out targets are tied to the exact account read for this picker opening.
use super::dialog::{Choice, Picker};
use serde_json::{json, Value};

#[derive(Default)]
pub struct Accounts {
    pub pending: usize,
    pub borrowed: bool,
    pub failed: bool,
    targets: Vec<Target>,
}

#[derive(Clone)]
pub struct Target {
    pub method: &'static str,
    pub params: Value,
}

impl Accounts {
    pub fn target(&self, id: &str) -> Option<Target> {
        self.targets.get(id.parse::<usize>().ok()?).cloned()
    }
}

impl Picker {
    fn add_logout(&mut self, label: &str, hint: &str, method: &'static str, params: Value) {
        let id = self.logout.targets.len().to_string();
        self.logout.targets.push(Target { method, params });
        self.choices.push(Choice::new(&id, label, hint));
    }

    pub fn logout_keys(&mut self, instances: &Value) {
        for item in instances.as_array().into_iter().flatten() {
            if item["auth"] != "api-key" || item["borrowed"] == true || item["default"] == true {
                continue;
            }
            let Some(instance) = item["id"].as_str() else {
                continue;
            };
            let driver = item["driver"].as_str().unwrap_or_default();
            let name = item["label"].as_str().unwrap_or(driver);
            self.add_logout(
                name,
                &trf!("Remove key · {instance}", "Supprimer la clé · {instance}"),
                "harness_provider_instance_remove",
                json!({ "instance": instance }),
            );
        }
    }

    pub fn logout_account(&mut self, engine: &str, provider: &str, account: &Value) {
        if account["connected"] != true {
            self.logout.failed |= account["error"].as_str().is_some_and(|s| !s.is_empty());
            return;
        }
        if account["borrowed"] == true || account["account"] == "cli" {
            self.logout.borrowed = true;
            return;
        }
        if let Some(providers) = account["connections"].as_array() {
            for entry in providers {
                let Some(id) = entry["id"].as_str() else {
                    continue;
                };
                for connection in entry["connections"].as_array().into_iter().flatten() {
                    let Some(credential) = connection["id"].as_str() else {
                        continue;
                    };
                    let label = connection["label"].as_str().unwrap_or(credential);
                    self.add_logout(
                        engine,
                        &format!("{id} · {label}"),
                        "harness_engine_sign_out",
                        json!({ "engine":engine, "provider":id, "credential":credential }),
                    );
                }
            }
        } else if matches!(provider, "chatgpt" | "claude" | "grok") {
            let id = account["account"].as_str().unwrap_or("default");
            self.add_logout(
                engine,
                id,
                "harness_logout",
                json!({"provider":provider,"account":id}),
            );
        }
    }

    pub fn logout_read(&mut self) {
        self.logout.pending = self.logout.pending.saturating_sub(1);
        self.empty = Some(if self.logout.pending != 0 {
            tr!("Checking accounts…", "Vérification des comptes…")
        } else if self.logout.failed {
            tr!(
                "Some accounts could not be checked. See /doctor.",
                "Certains comptes sont inaccessibles. Consulte /diagnostic."
            )
        } else if self.logout.borrowed {
            tr!(
                "Sign out in the original CLI.",
                "Déconnecte-toi dans le CLI d’origine."
            )
        } else {
            tr!(
                "No managed account is signed in",
                "Aucun compte géré n’est connecté"
            )
        });
    }
}
