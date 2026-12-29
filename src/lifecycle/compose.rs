//! Scenarios 2 & 3 driver: Amoeba drives a multi-container stack through the
//! `docker compose` CLI. For a pre-existing compose file (Scenario 2) it
//! shells out directly against it. For an inline `stack_spec.services` block
//! (Scenario 3) it regenerates an equivalent compose file on disk before
//! every `ensure_started`, then drives it through the identical CLI path.

use super::driver::{DriverError, resolve_env_from_secret};
use super::sandbox;
use crate::config::schema::{InlineComposeService, StackSpec};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;

pub struct ComposeDriver {
    compose_file: PathBuf,
    project_name: String,
    /// Which compose service the gateway routes to (`placement.primary_service`).
    primary_service: String,
    env_from_secret: HashMap<String, String>,
    /// `Some` for an inline (Scenario 3) stack: regenerated to `compose_file`
    /// before every `ensure_started`. `None` for a pre-existing file
    /// (Scenario 2), which Amoeba never touches.
    inline: Option<StackSpec>,
    /// The app's own network and whether the app has egress, when the app is
    /// sandboxed and its compose file was pointed at it at install.
    app_network: Option<(String, bool)>,
    /// The compose file came with an installed app, so `docker compose` runs
    /// without the gateway's own variables.
    confined: bool,
    /// See [`Self::installed`].
    installed: bool,
}

impl ComposeDriver {
    pub fn for_compose_file(
        path: &str,
        project_name: &str,
        primary_service: &str,
        env_from_secret: HashMap<String, String>,
    ) -> Self {
        Self {
            compose_file: PathBuf::from(path),
            project_name: project_name.to_string(),
            primary_service: primary_service.to_string(),
            env_from_secret,
            inline: None,
            app_network: None,
            confined: false,
            installed: false,
        }
    }

    pub fn for_inline(
        generated_path: PathBuf,
        project_name: &str,
        primary_service: &str,
        env_from_secret: HashMap<String, String>,
        stack: StackSpec,
    ) -> Self {
        Self {
            compose_file: generated_path,
            project_name: project_name.to_string(),
            primary_service: primary_service.to_string(),
            env_from_secret,
            inline: Some(stack),
            app_network: None,
            confined: false,
            installed: false,
        }
    }

    /// Keeps the gateway's own variables from the stack's compose file.
    pub fn confined(mut self) -> Self {
        self.confined = true;
        self
    }

    /// The stack came with an app, whose name is then its compose project.
    pub fn installed(mut self) -> Self {
        self.installed = true;
        self
    }

    /// Refuses an app installed before [`sandbox::reserved_stack_name`] was
    /// checked, and stops its containers. Not with `docker compose stop`,
    /// which goes by project and service and could stop the gateway.
    pub async fn refuse_reserved_name(&self) -> Result<(), DriverError> {
        if !self.installed {
            return Ok(());
        }
        let project = sandbox::gateway_names().await.project;
        let Some(mut why) = sandbox::reserved_stack_name(&self.project_name, project.as_deref())
        else {
            return Ok(());
        };
        if let Err(e) =
            sandbox::on_stack_containers(&self.project_name, &self.compose_file, &["stop"]).await
        {
            why = format!("{why}. Stopping the app failed: {e}");
        }
        tracing::error!(app = %self.project_name, "app refused and stopped: {why}");
        Err(DriverError::Unavailable(why))
    }

    /// Runs the stack on `network`, internal and shared only with the
    /// gateway; with `egress`, its services also join the egress network.
    pub fn with_app_network(mut self, network: String, egress: bool) -> Self {
        self.app_network = Some((network, egress));
        self
    }

    /// Creates the app's network and attaches the gateway to it.
    async fn prepare_network(&self) -> Result<(), DriverError> {
        let Some((network, egress)) = &self.app_network else {
            return Ok(());
        };
        let internal = &true;
        if *egress {
            let found =
                Self::docker(&["network", "inspect", super::sandbox::EGRESS_NETWORK]).await?;
            if !found.status.success() {
                let option = format!(
                    "{}={}",
                    super::sandbox::NO_ICC_OPTION.0,
                    super::sandbox::NO_ICC_OPTION.1
                );
                // Fails harmlessly when another app created it first.
                let _ = Self::docker(&[
                    "network",
                    "create",
                    "-o",
                    &option,
                    super::sandbox::EGRESS_NETWORK,
                ])
                .await;
            }
        }
        let inspect = Self::docker(&["network", "inspect", "-f", "{{.Internal}}", network]).await?;
        let found = String::from_utf8_lossy(&inspect.stdout).trim().to_string();
        if !inspect.status.success() || found != internal.to_string() {
            if inspect.status.success() {
                // Egress changed: the internal flag cannot change in place.
                let _ = self.run(&["down"]).await;
                let _ = Self::docker(&["network", "rm", network]).await;
            }
            let label = format!("amoeba.app={}", self.project_name);
            // A range of its own, not one from Docker's pools.
            super::subnet::create_with_free_subnet(
                super::subnet::COMPOSE_PREFIX,
                Self::used_subnets,
                |block| {
                    let label = &label;
                    async move {
                        let block = block.map(|b| b.to_string());
                        let mut args = vec!["network", "create", "--label", label];
                        if *internal {
                            args.push("--internal");
                        }
                        if let Some(block) = &block {
                            args.extend(["--subnet", block]);
                        }
                        args.push(network);
                        let create = Self::docker(&args).await?;
                        Self::check_success("docker network create", &create)
                    }
                },
            )
            .await?;
        }
        if let Some(gateway) = super::sandbox::gateway_container() {
            // Fails harmlessly when the gateway is already attached.
            let _ = Self::docker(&["network", "connect", network, &gateway]).await;
        }
        Ok(())
    }

    /// The IPv4 ranges Docker's networks hold now.
    async fn used_subnets() -> Result<Vec<super::subnet::Ipv4Net>, DriverError> {
        let list = Self::docker(&["network", "ls", "-q"]).await?;
        Self::check_success("docker network ls", &list)?;
        let ids = String::from_utf8_lossy(&list.stdout).into_owned();
        let mut args = vec![
            "network",
            "inspect",
            "-f",
            "{{range .IPAM.Config}}{{.Subnet}} {{end}}",
        ];
        args.extend(ids.split_whitespace());
        // A network removed since the listing only drops out of the output.
        let inspect = Self::docker(&args).await?;
        let out = String::from_utf8_lossy(&inspect.stdout);
        Ok(super::subnet::parse_used(out.split_whitespace()))
    }

    async fn docker(args: &[&str]) -> Result<std::process::Output, DriverError> {
        Ok(Command::new("docker")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?)
    }

    pub async fn ensure_started(&self) -> Result<(), DriverError> {
        self.refuse_reserved_name().await?;
        if let Some(stack) = &self.inline {
            self.regenerate(stack)?;
        }
        self.prepare_network().await?;

        let output = if self.service_exists().await? {
            self.run(&["start"]).await?
        } else {
            self.run(&["up", "-d"]).await?
        };
        Self::check_success("docker compose up/start", &output)
    }

    pub async fn stop(&self) -> Result<(), DriverError> {
        let output = self.run(&["stop"]).await?;
        Self::check_success("docker compose stop", &output)
    }

    /// Full teardown. Intentionally **not** called from the reaper/proxy —
    /// cooldown always means `stop`, so containers/networks stick around for
    /// a fast restart. Exposed for a future admin-triggered teardown action.
    #[allow(dead_code)]
    pub async fn down(&self) -> Result<(), DriverError> {
        let output = self.run(&["down"]).await?;
        Self::check_success("docker compose down", &output)
    }

    async fn service_exists(&self) -> Result<bool, DriverError> {
        let output = self
            .run(&["ps", "-q", self.primary_service.as_str()])
            .await?;
        Ok(!output.stdout.is_empty())
    }

    fn regenerate(&self, stack: &StackSpec) -> Result<(), DriverError> {
        let services = stack
            .services
            .as_ref()
            .expect("validated at load time: inline stack_spec always has services");
        let document = generate_compose_document(stack, services);

        if let Some(parent) = self.compose_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let contents = serde_json::to_vec_pretty(&document)
            .expect("generated compose document is always valid JSON");
        std::fs::write(&self.compose_file, contents)?;

        if !stack.env_vars.is_empty()
            && let Some(parent) = self.compose_file.parent()
        {
            let contents: String = stack
                .env_vars
                .iter()
                .map(|(k, v)| format!("{k}={v}\n"))
                .collect();
            std::fs::write(parent.join(".env"), contents)?;
        }

        Ok(())
    }

    async fn run(&self, args: &[&str]) -> Result<std::process::Output, DriverError> {
        Ok(self.command(args)?.output().await?)
    }

    fn command(&self, args: &[&str]) -> Result<Command, DriverError> {
        let secret_env = resolve_env_from_secret(&self.env_from_secret)?;

        let mut cmd = Command::new("docker");
        cmd.arg("compose")
            .arg("-f")
            .arg(&self.compose_file)
            .arg("-p")
            .arg(&self.project_name);

        if let Some(stack) = &self.inline
            && !stack.env_vars.is_empty()
            && let Some(parent) = self.compose_file.parent()
        {
            cmd.arg("--env-file").arg(parent.join(".env"));
        }

        let mut app_env = super::sandbox::identity_env(&self.project_name);
        app_env.extend(secret_env);
        if self.confined {
            super::sandbox::confine_compose_env(&mut cmd, app_env);
        } else {
            cmd.envs(app_env);
        }
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        Ok(cmd)
    }

    fn check_success(command: &str, output: &std::process::Output) -> Result<(), DriverError> {
        if output.status.success() {
            Ok(())
        } else {
            Err(DriverError::CommandFailed {
                command: command.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }
    }
}

/// Builds the compose document (as JSON — a valid superset of YAML, so
/// `docker compose -f` accepts it regardless of the `.yml` extension used on
/// disk) for an inline `stack_spec.services` block.
///
/// Every network referenced by a service defaults to `external: true` (must
/// already exist) unless `stack.networks` explicitly marks it otherwise —
/// Compose requires every referenced network to be declared, and defaulting
/// to "must already exist" fails loud (a clear "network not found" from
/// `docker compose`) rather than silently creating an isolated network that
/// breaks connectivity to a shared one (e.g. the gateway's own network).
pub(super) fn generate_compose_document(
    stack: &StackSpec,
    services: &HashMap<String, InlineComposeService>,
) -> Value {
    let mut networks_referenced: BTreeSet<&str> = BTreeSet::new();
    let mut compose_services = Map::new();

    for (name, svc) in services {
        for net in &svc.networks {
            networks_referenced.insert(net.as_str());
        }

        let mut entry = Map::new();
        entry.insert("image".to_string(), json!(svc.image));
        if let Some(container_name) = &svc.container_name {
            entry.insert("container_name".to_string(), json!(container_name));
        }
        if !svc.ports.is_empty() {
            entry.insert("ports".to_string(), json!(svc.ports));
        }
        if !svc.depends_on.is_empty() {
            entry.insert("depends_on".to_string(), json!(svc.depends_on));
        }
        if !svc.networks.is_empty() {
            entry.insert("networks".to_string(), json!(svc.networks));
        }
        compose_services.insert(name.clone(), Value::Object(entry));
    }

    let mut networks_section = Map::new();
    for net in networks_referenced {
        let external = stack
            .networks
            .get(net)
            .map(|spec| spec.external)
            .unwrap_or(true);
        networks_section.insert(net.to_string(), json!({ "external": external }));
    }

    let mut document = Map::new();
    if let Some(version) = &stack.compose_version {
        document.insert("version".to_string(), json!(version));
    }
    document.insert("services".to_string(), Value::Object(compose_services));
    if !networks_section.is_empty() {
        document.insert("networks".to_string(), Value::Object(networks_section));
    }

    Value::Object(document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::InlineNetworkSpec;

    fn inline_service(image: &str, networks: &[&str]) -> InlineComposeService {
        InlineComposeService {
            image: image.to_string(),
            container_name: None,
            ports: vec![],
            depends_on: vec![],
            networks: networks.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn empty_stack_spec() -> StackSpec {
        StackSpec {
            compose_file: None,
            project_name: Some("brms".to_string()),
            compose_version: Some("3.8".to_string()),
            env_vars: HashMap::new(),
            services: None,
            networks: HashMap::new(),
        }
    }

    #[test]
    fn referenced_network_without_explicit_entry_defaults_to_external() {
        let stack = empty_stack_spec();
        let services = HashMap::from([(
            "brms".to_string(),
            inline_service("gorules/brms:latest", &["proxy-network"]),
        )]);

        let document = generate_compose_document(&stack, &services);
        let networks = document.get("networks").unwrap().as_object().unwrap();
        assert_eq!(networks["proxy-network"]["external"], json!(true));
    }

    #[test]
    fn explicit_network_override_is_respected() {
        let mut stack = empty_stack_spec();
        stack.networks.insert(
            "gorules_network".to_string(),
            InlineNetworkSpec { external: false },
        );
        let services = HashMap::from([(
            "brms".to_string(),
            inline_service("gorules/brms:latest", &["gorules_network"]),
        )]);

        let document = generate_compose_document(&stack, &services);
        let networks = document.get("networks").unwrap().as_object().unwrap();
        assert_eq!(networks["gorules_network"]["external"], json!(false));
    }

    #[test]
    fn services_section_includes_expected_fields() {
        let stack = empty_stack_spec();
        let mut brms = inline_service("gorules/brms:latest", &["gorules_network", "proxy-network"]);
        brms.container_name = Some("gorules-brms".to_string());
        brms.ports = vec!["3000".to_string()];
        brms.depends_on = vec!["postgres".to_string()];
        let services = HashMap::from([("brms".to_string(), brms)]);

        let document = generate_compose_document(&stack, &services);
        let brms_entry = &document["services"]["brms"];
        assert_eq!(brms_entry["image"], json!("gorules/brms:latest"));
        assert_eq!(brms_entry["container_name"], json!("gorules-brms"));
        assert_eq!(brms_entry["ports"], json!(["3000"]));
        assert_eq!(brms_entry["depends_on"], json!(["postgres"]));
    }

    #[test]
    fn no_networks_section_when_no_service_references_any() {
        let stack = empty_stack_spec();
        let services = HashMap::from([(
            "brms".to_string(),
            inline_service("gorules/brms:latest", &[]),
        )]);

        let document = generate_compose_document(&stack, &services);
        assert!(document.get("networks").is_none());
    }

    /// What `docker` would be run with, from a fake one that prints it.
    #[cfg(unix)]
    async fn seen_by_docker(mut cmd: Command, dir: &std::path::Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let docker = dir.join("docker");
        std::fs::write(&docker, "#!/bin/sh\necho \"args $*\"\nexec /usr/bin/env\n").unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        cmd.env("PATH", format!("{}:{path}", dir.display()));
        let out = cmd.output().await.unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    // @lat: [[gateway#Sandbox#Compose apps never see the gateway's variables]]
    #[cfg(unix)]
    #[tokio::test]
    async fn an_installed_stack_never_sees_the_gateways_variables() {
        unsafe { std::env::set_var("AMOEBA_TEST_COMPOSE_GATEWAY_KEY", "signing-key") };
        let dir = tempfile::tempdir().unwrap();
        let driver =
            || ComposeDriver::for_compose_file("/s/compose.yaml", "web", "web", HashMap::new());

        let cmd = driver().confined().command(&["up", "-d"]).unwrap();
        let seen = seen_by_docker(cmd, dir.path()).await;
        assert!(seen.contains("args compose -f /s/compose.yaml -p web up -d"));
        assert!(!seen.contains("signing-key"), "{seen}");
        // Still there: where Docker's sign-ins are, and the app's identity.
        assert!(seen.contains("\nHOME="), "{seen}");
        assert!(seen.contains("AMOEBA_SERVICE_NAME=web"), "{seen}");

        // A stack an admin wrote by hand runs as before.
        let cmd = driver().command(&["up", "-d"]).unwrap();
        assert!(
            seen_by_docker(cmd, dir.path())
                .await
                .contains("signing-key")
        );
    }
}
