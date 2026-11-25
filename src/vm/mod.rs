pub mod types;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, RwLock};
use tracing::debug;

use crate::config::{
    AppConfig, GuestConfig, KdnetConfig, SnapshotPolicy, TimeoutConfig, VmInstanceConfig,
    expand_env_vars,
};
use crate::error::{VmError, is_encrypted_vm_auth_failure};
use crate::vmrun::{VmrunClient, VmrunOutput};
use crate::winutil::{
    capture_workstation_window_to_png, is_process_running, normalize_vmx_path, vmx_exists,
    vmx_is_encrypted, workstation_window_on_primary_monitor,
};

pub use types::{RestartMode, SnapshotList, ToolsState, VmPowerState};

const POWER_CACHE_TTL: Duration = Duration::from_secs(2);
const TOOLS_CACHE_TTL: Duration = Duration::from_secs(5);

/// The active VM plus every per-VM resource resolved from config. Operations
/// capture this snapshot, so switching the active VM mid-operation cannot
/// redirect an in-flight command.
#[derive(Clone, Debug)]
pub struct ActiveVm {
    pub name: String,
    pub vmx_path: String,
    pub vm_password: String,
    /// Detected from the .vmx itself, not merely from config. A stale
    /// VmPassword after decryption is therefore harmless.
    pub encrypted: bool,
    pub guest_username: String,
    pub guest_password: String,
    pub headless: bool,
    pub kdnet: Option<KdnetConfig>,
    pub guest: GuestConfig,
    pub snapshot_policy: SnapshotPolicy,
    pub timeouts: TimeoutConfig,
    pub restore_tab: bool,
    pub configured: bool,
}

impl ActiveVm {
    fn from_instance(vm: &VmInstanceConfig, config: &AppConfig) -> Self {
        Self {
            name: vm.name.clone(),
            vmx_path: vm.vmx_path.clone(),
            vm_password: vm.vm_password.clone(),
            encrypted: vmx_is_encrypted(&vm.vmx_path).unwrap_or(!vm.vm_password.is_empty()),
            guest_username: vm.guest_username.clone(),
            guest_password: vm.guest_password.clone(),
            headless: vm.headless,
            kdnet: vm.kdnet.clone(),
            guest: vm.guest_settings(&config.guest),
            snapshot_policy: vm.snapshot_policy(&config.security),
            timeouts: vm.timeouts(&config.timeouts),
            restore_tab: vm.restore_tab,
            configured: true,
        }
    }

    pub fn password(&self) -> Option<&str> {
        (self.encrypted && !self.vm_password.is_empty()).then_some(self.vm_password.as_str())
    }

    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }
}

/// A captured guest display, resized/JPEG-encoded for LLM vision.
#[derive(Debug)]
pub struct Screenshot {
    pub saved_path: PathBuf,
    pub image: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub source_bytes: u64,
    /// "guest (vmrun captureScreen)" or "host Workstation window".
    pub source: &'static str,
    /// Guest-capture failure that triggered the host fallback.
    pub fallback_reason: Option<String>,
}

#[derive(Debug)]
struct StateCache {
    power: VmPowerState,
    power_at: Option<Instant>,
    tools: ToolsState,
    tools_at: Option<Instant>,
    /// Set when vm_start/vm_restart succeeds; cleared once Tools reports
    /// running or a power operation ends the boot. Used to flag stuck boots.
    boot_started_at: Option<Instant>,
}

impl Default for StateCache {
    fn default() -> Self {
        Self {
            power: VmPowerState::Unknown,
            power_at: None,
            tools: ToolsState::Unknown,
            tools_at: None,
            boot_started_at: None,
        }
    }
}

/// Owns the active target and serializes all VMware access through
/// [`VmrunClient`]. Caches power/tools state so status queries do not queue
/// behind long vmrun operations.
pub struct VmController {
    config: Arc<AppConfig>,
    vmrun: VmrunClient,
    active: RwLock<Option<ActiveVm>>,
    cache: Mutex<StateCache>,
    config_path: Option<PathBuf>,
    /// Workstation UI executable, used to reopen tabs closed by offline
    /// snapshot operations. None when it cannot be located.
    vmware_ui: Option<PathBuf>,
}

impl VmController {
    pub fn new(config: Arc<AppConfig>, config_path: Option<PathBuf>) -> Result<Self, VmError> {
        if !Path::new(&config.vm.vmrun_path).is_file() {
            return Err(VmError::VmrunUnavailable(format!(
                "vmrun not found at '{}'. Set Vm:VmrunPath in the config file.",
                config.vm.vmrun_path
            )));
        }
        let vmrun = VmrunClient::new(PathBuf::from(&config.vm.vmrun_path));
        let active = config
            .vm
            .resolve_default()
            .map(|vm| ActiveVm::from_instance(vm, &config));
        let vmware_ui = resolve_vmware_ui(&config);
        Ok(Self {
            config,
            vmrun,
            active: RwLock::new(active),
            cache: Mutex::new(StateCache::default()),
            config_path,
            vmware_ui,
        })
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Active target with encryption re-detected from the .vmx, so encrypting
    /// or decrypting a VM at runtime takes effect without a restart.
    pub async fn active_vm(&self) -> Option<ActiveVm> {
        let mut guard = self.active.write().await;
        let vm = guard.as_mut()?;
        if let Some(encrypted) = vmx_is_encrypted(&vm.vmx_path) {
            vm.encrypted = encrypted;
        }
        Some(vm.clone())
    }

    pub async fn require_active(&self) -> Result<ActiveVm, VmError> {
        self.active_vm().await.ok_or_else(VmError::no_active_vm)
    }

    /// Guest operations require a running VM, VMware Tools responding, and a
    /// configured guest username. Empty guest passwords are allowed if the
    /// guest policy permits them (VIX enforces the policy).
    pub async fn guest_ready(&self) -> Result<ActiveVm, VmError> {
        let vm = self.require_active().await?;
        let power = self.power_state_for(&vm.vmx_path).await;
        if power != VmPowerState::Running {
            return Err(VmError::Refused(format!(
                "VM '{}' is {power}. Guest operations require a running VM. Call vm_start \
                 and wait until get_system_state reports power=running and VMware Tools=running.",
                vm.name
            )));
        }
        let tools = self.tools_state().await;
        if tools != ToolsState::Running {
            return Err(VmError::Refused(format!(
                "VMware Tools on '{}' is {tools}. Wait for the guest desktop and tools service, \
                 then call get_system_state. A boot anomaly screenshot is available via \
                 vm_screenshot.",
                vm.name
            )));
        }
        if vm.guest_username.trim().is_empty() {
            return Err(VmError::Other(format!(
                "GuestUsername is not configured for VM '{}'. Set it in the per-VM Guest \
                 configuration before running guest operations.",
                vm.name
            )));
        }
        Ok(vm)
    }

    /// Run one vmrun command with the active VM's encryption password. Used by
    /// the guest execution layer so all VMware access stays serialized.
    pub(crate) async fn run_guest_vmrun(
        &self,
        vm: &ActiveVm,
        args: &[String],
        timeout: Duration,
        operation: &str,
    ) -> Result<VmrunOutput, VmError> {
        match self
            .vmrun
            .run(vm.password(), args, timeout, operation)
            .await
        {
            Err(VmError::Timeout { seconds, .. }) => Err(VmError::timeout(
                operation,
                seconds,
                "The guest operation may still be running inside the VM. Guest command cleanup is \
                 attempted best-effort; partial output is retained in the job. The VM itself was \
                 not powered off.",
            )),
            other => other,
        }
    }

    /// Guest IP as reported by VMware Tools, used to locate the optional guest
    /// HTTP agent.
    pub(crate) async fn guest_ip(&self, vm: &ActiveVm) -> Result<String, VmError> {
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "getGuestIPAddress".to_string(),
            vm.vmx_path.clone(),
        ];
        let output = self
            .run_guest_vmrun(vm, &args, Duration::from_secs(10), "guest_ip")
            .await?;
        if !output.success() {
            return Err(VmError::command_failed("guest_ip", output.detail()));
        }
        let ip = output.stdout.trim();
        if ip.parse::<std::net::IpAddr>().is_err() {
            return Err(VmError::Other(format!(
                "VMware Tools reported an invalid guest IP address: '{ip}'."
            )));
        }
        Ok(ip.to_string())
    }

    // ═══════════════════════════════════════════════════════════════
    //  TARGET SELECTION
    // ═══════════════════════════════════════════════════════════════

    /// Switch to a configured VM by name.
    pub async fn select_vm(&self, name: &str) -> Result<String, VmError> {
        let name = name.trim();
        let instance =
            self.config
                .vm
                .find_instance(name)
                .cloned()
                .ok_or_else(|| VmError::UnknownVm {
                    name: name.to_string(),
                    available: self.available_names(),
                    hint: "Use vm_list to see configured names, or vm_set_target with a .vmx path."
                        .to_string(),
                })?;
        let target = ActiveVm::from_instance(&instance, &self.config);
        let previous = self.install_target(target.clone()).await;
        let power = self.power_state_for(&target.vmx_path).await;

        let mut message = format!(
            "Active VM is now '{}' ({}). Power state: {power}.",
            target.name, target.vmx_path
        );
        if let Some(previous) = previous.filter(|old| old.vmx_path != target.vmx_path) {
            message.push_str(&format!(
                " Previous target was '{}' ({}).",
                previous.name, previous.vmx_path
            ));
        }
        message.push(' ');
        message.push_str(guidance_for(power));
        Ok(message)
    }

    /// Switch to an arbitrary .vmx path, optionally with explicit credentials.
    /// Values not supplied are inherited from a configured instance with the
    /// same .vmx path, when one exists.
    pub async fn set_target(
        &self,
        vmx_path: &str,
        name: Option<String>,
        vm_password: Option<String>,
        guest_username: Option<String>,
        guest_password: Option<String>,
    ) -> Result<String, VmError> {
        let path = expand_env_vars(vmx_path.trim());
        if path.is_empty() {
            return Err(VmError::InvalidVmxPath {
                path: path.clone(),
                reason: "path is empty".to_string(),
            });
        }
        let looks_like_vmx = Path::new(&path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("vmx"));
        if !looks_like_vmx {
            return Err(VmError::InvalidVmxPath {
                path: path.clone(),
                reason: "expected an absolute path to a .vmx file".to_string(),
            });
        }
        if !vmx_exists(&path) {
            return Err(VmError::InvalidVmxPath {
                path: path.clone(),
                reason: "file does not exist".to_string(),
            });
        }

        let normalized = normalize_vmx_path(&path);
        let configured = self
            .config
            .vm
            .instances
            .iter()
            .find(|vm| normalize_vmx_path(&vm.vmx_path) == normalized);

        let target = if let Some(instance) = configured {
            let mut target = ActiveVm::from_instance(instance, &self.config);
            target.vmx_path = path.clone();
            target.encrypted = vmx_is_encrypted(&path).unwrap_or(!target.vm_password.is_empty());
            target.name = name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| target.name.clone());
            if let Some(password) = vm_password {
                target.vm_password = password;
            }
            if let Some(user) = guest_username {
                target.guest_username = user;
            }
            if let Some(password) = guest_password {
                target.guest_password = password;
            }
            target
        } else {
            let vm_password = vm_password.unwrap_or_default();
            let encrypted = vmx_is_encrypted(&path).unwrap_or(!vm_password.is_empty());
            ActiveVm {
                name: name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
                    Path::new(&path)
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or("ad-hoc-vm")
                        .to_string()
                }),
                vmx_path: path.clone(),
                vm_password,
                encrypted,
                guest_username: guest_username.unwrap_or_default(),
                guest_password: guest_password.unwrap_or_default(),
                headless: false,
                kdnet: None,
                guest: self.config.guest.clone(),
                snapshot_policy: SnapshotPolicy::from_global(&self.config.security),
                timeouts: self.config.timeouts.clone(),
                restore_tab: true,
                configured: false,
            }
        };

        let previous = self.install_target(target.clone()).await;
        let power = self.power_state_for(&target.vmx_path).await;
        let mut message = format!(
            "VM target switched to '{}' ({}). Power state: {power}.",
            target.name, target.vmx_path
        );
        if let Some(previous) = previous.filter(|old| old.vmx_path != target.vmx_path) {
            message.push_str(&format!(" Previous target was '{}'.", previous.name));
        }
        message.push(' ');
        message.push_str(guidance_for(power));
        Ok(message)
    }

    async fn install_target(&self, target: ActiveVm) -> Option<ActiveVm> {
        let previous = self.active.write().await.replace(target);
        self.reset_cache().await;
        previous
    }

    fn available_names(&self) -> String {
        if self.config.vm.instances.is_empty() {
            "(none configured; use vm_set_target)".to_string()
        } else {
            self.config.vm.names().join(", ")
        }
    }

    // ═══════════════════════════════════════════════════════════════
    //  POWER STATE
    // ═══════════════════════════════════════════════════════════════

    /// Power state for a specific .vmx path. Only the active VM's state is
    /// cached; other paths are always queried live.
    async fn power_state_for(&self, vmx_path: &str) -> VmPowerState {
        let is_active = self.is_active_path(vmx_path).await;

        if is_active {
            let cached = self.cached_power().await;
            {
                let cache = self.cache.lock().await;
                if cache.power == VmPowerState::Paused {
                    // `vmrun list` cannot distinguish paused from running, so
                    // trust the explicit pause state until a power command
                    // changes it.
                    return VmPowerState::Paused;
                }
                if let Some(at) = cache.power_at
                    && at.elapsed() < POWER_CACHE_TTL
                {
                    return cache.power;
                }
            }
            if self.vmrun.is_busy() {
                return cached;
            }
        }

        match self.running_vmx_paths().await {
            Ok(running) => {
                let state = if running.contains(&normalize_vmx_path(vmx_path)) {
                    VmPowerState::Running
                } else if vm_is_suspended(vmx_path) {
                    VmPowerState::Suspended
                } else {
                    VmPowerState::Off
                };
                if is_active {
                    self.commit_power(vmx_path, state).await;
                }
                state
            }
            Err(err) => {
                debug!(%err, %vmx_path, "power state query failed; using cache");
                if is_active {
                    self.cached_power().await
                } else {
                    VmPowerState::Unknown
                }
            }
        }
    }

    async fn running_vmx_paths(&self) -> Result<HashSet<String>, VmError> {
        let args = vec!["-T".to_string(), "ws".to_string(), "list".to_string()];
        let output = self
            .vmrun
            .run(
                None,
                &args,
                secs(self.config.timeouts.vm_list_seconds),
                "vmrun list",
            )
            .await?;
        if !output.success() {
            return Err(VmError::command_failed("vm_list", output.detail()));
        }
        Ok(types::parse_running_vmx_paths(&output.stdout))
    }

    async fn is_active_path(&self, vmx_path: &str) -> bool {
        self.active
            .read()
            .await
            .as_ref()
            .is_some_and(|vm| normalize_vmx_path(&vm.vmx_path) == normalize_vmx_path(vmx_path))
    }

    async fn cached_power(&self) -> VmPowerState {
        self.cache.lock().await.power
    }

    async fn commit_power(&self, target_vmx: &str, state: VmPowerState) {
        if !self.is_active_path(target_vmx).await {
            return;
        }
        let mut cache = self.cache.lock().await;
        cache.power = state;
        cache.power_at = Some(Instant::now());
        if state != VmPowerState::Running {
            cache.tools = ToolsState::Unknown;
            cache.tools_at = None;
            cache.boot_started_at = None;
        }
    }

    async fn note_boot_started(&self, target_vmx: &str) {
        if !self.is_active_path(target_vmx).await {
            return;
        }
        let mut cache = self.cache.lock().await;
        cache.boot_started_at = Some(Instant::now());
        cache.tools = ToolsState::Unknown;
        cache.tools_at = None;
    }

    async fn boot_age_seconds(&self, target_vmx: &str) -> Option<u64> {
        if !self.is_active_path(target_vmx).await {
            return None;
        }
        self.cache
            .lock()
            .await
            .boot_started_at
            .map(|started| started.elapsed().as_secs())
    }

    /// Wait up to `wait_seconds` for VMware Tools to report "running".
    /// Returns the last observed state. `0` skips the wait.
    async fn boot_status_after_wait(&self, vm: &ActiveVm, wait_seconds: Option<u64>) -> String {
        let wait = wait_seconds.unwrap_or(vm.timeouts.tools_wait_seconds);
        if wait == 0 {
            return " Boot watch armed: call get_system_state in ~30s; if VMware Tools is not \
                    running, call vm_screenshot to inspect the guest display."
                .to_string();
        }

        let had_boot_watch = self.boot_age_seconds(&vm.vmx_path).await.is_some();
        let tools = self.wait_for_tools(vm, wait).await;
        match tools {
            ToolsState::Running => {
                let settle = vm.timeouts.desktop_settle_seconds;
                if had_boot_watch && settle > 0 {
                    tokio::time::sleep(Duration::from_secs(settle.min(120))).await;
                    format!(
                        " VMware Tools is running; waited {settle}s for the guest desktop to \
                         settle, so screenshots and guest operations should work."
                    )
                } else {
                    " VMware Tools is running; the guest is healthy.".to_string()
                }
            }
            ToolsState::NotRunning => format!(
                " WARNING: VMware Tools is not running after {wait}s. The guest may be stuck at \
                 Windows Startup Repair, a BSOD, a login prompt, a stalled boot, or the tools \
                 service may be stopped. Call vm_screenshot to see the guest display, then decide \
                 whether to restore a snapshot."
            ),
            ToolsState::Unknown => format!(
                " WARNING: could not determine VMware Tools state after {wait}s (checkToolsState \
                 failed or timed out). Call get_system_state and vm_screenshot; the guest may be at \
                 Startup Repair or a BSOD."
            ),
        }
    }

    async fn wait_for_tools(&self, vm: &ActiveVm, seconds: u64) -> ToolsState {
        let deadline = Instant::now() + Duration::from_secs(seconds.max(1));
        loop {
            let state = self.probe_tools_state(vm).await;
            if state == ToolsState::Running {
                self.cache_tools_state(vm, state).await;
                return state;
            }
            let now = Instant::now();
            if now >= deadline {
                self.cache_tools_state(vm, state).await;
                return state;
            }
            tokio::time::sleep((deadline - now).min(Duration::from_secs(3))).await;
        }
    }

    /// Direct checkToolsState probe, bypassing the tools cache.
    async fn probe_tools_state(&self, vm: &ActiveVm) -> ToolsState {
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "checkToolsState".to_string(),
            vm.vmx_path.clone(),
        ];
        match self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_tools_check_seconds),
                "vm_tools_check",
            )
            .await
        {
            Ok(output) if output.success() => {
                match output.stdout.trim().to_ascii_lowercase().as_str() {
                    "running" => ToolsState::Running,
                    "installed" => ToolsState::NotRunning,
                    _ => ToolsState::Unknown,
                }
            }
            _ => ToolsState::Unknown,
        }
    }

    async fn cache_tools_state(&self, vm: &ActiveVm, state: ToolsState) {
        if !self.is_active_path(&vm.vmx_path).await {
            return;
        }
        let mut cache = self.cache.lock().await;
        cache.tools = state;
        cache.tools_at = Some(Instant::now());
        if state == ToolsState::Running {
            cache.boot_started_at = None;
        }
    }

    async fn invalidate_power(&self, target_vmx: &str) {
        if !self.is_active_path(target_vmx).await {
            return;
        }
        self.reset_cache().await;
    }

    async fn reset_cache(&self) {
        *self.cache.lock().await = StateCache::default();
    }

    // ═══════════════════════════════════════════════════════════════
    //  POWER OPERATIONS
    // ═══════════════════════════════════════════════════════════════

    pub async fn start(
        &self,
        requested_headless: Option<bool>,
        wait_for_tools_seconds: Option<u64>,
    ) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let prior = self.power_state_for(&vm.vmx_path).await;
        match prior {
            VmPowerState::Running => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is already running. Use vm_restart to reboot it, or vm_stop then \
                     vm_start to restore a Workstation tab (GUI is the default).",
                    vm.name
                )));
            }
            VmPowerState::Paused => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is paused. Call vm_resume to continue it, or vm_stop hard=true to \
                     power it off.",
                    vm.name
                )));
            }
            _ => {}
        }

        let launched = self.launch(&vm, requested_headless).await?;
        self.note_boot_started(&vm.vmx_path).await;
        let boot = self
            .boot_status_after_wait(&vm, wait_for_tools_seconds)
            .await;
        let resumed = prior == VmPowerState::Suspended;
        Ok(format!(
            "VM '{}' {} ({}; {}). Power state: running.{boot}",
            vm.name,
            if resumed {
                "resumed from suspended state"
            } else {
                "started"
            },
            if launched.headless {
                "headless/nogui"
            } else {
                "GUI"
            },
            launched.reason,
        ))
    }

    /// Run vmrun start with GUI/headless resolution. Callers own precondition
    /// checks. Returns how the VM was started.
    async fn launch(
        &self,
        vm: &ActiveVm,
        requested_headless: Option<bool>,
    ) -> Result<LaunchInfo, VmError> {
        let choice = self.resolve_headless(vm, requested_headless);
        let mut args = vec!["-T".to_string(), "ws".to_string(), "start".to_string()];
        args.push(vm.vmx_path.clone());
        args.push(if choice.headless { "nogui" } else { "gui" }.to_string());

        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_start_seconds),
                "vm_start",
            )
            .await;
        let output = match output {
            Ok(output) => output,
            Err(err) => {
                self.invalidate_power(&vm.vmx_path).await;
                return Err(err);
            }
        };
        if !output.success() {
            self.invalidate_power(&vm.vmx_path).await;
            return Err(VmError::command_failed("vm_start", output.detail()));
        }
        self.commit_power(&vm.vmx_path, VmPowerState::Running).await;
        Ok(choice)
    }

    fn resolve_headless(&self, vm: &ActiveVm, requested: Option<bool>) -> LaunchInfo {
        if let Some(headless) = requested {
            return LaunchInfo {
                headless,
                reason: if headless {
                    "headless requested"
                } else {
                    "GUI requested"
                },
            };
        }
        if is_process_running("vmware.exe") {
            return LaunchInfo {
                headless: false,
                reason: "VMware Workstation is running, so the GUI keeps the existing VM tab",
            };
        }
        LaunchInfo {
            headless: vm.headless,
            reason: if vm.headless {
                "instance Headless=true"
            } else {
                "instance Headless=false"
            },
        }
    }

    pub async fn stop(&self, hard: bool) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let state = self.power_state_for(&vm.vmx_path).await;
        match state {
            VmPowerState::Off => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is already powered off.",
                    vm.name
                )));
            }
            VmPowerState::Suspended => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is suspended, not running. Call vm_start to resume it first.",
                    vm.name
                )));
            }
            VmPowerState::Paused if !hard => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is paused. Call vm_resume first, or vm_stop with hard=true to force \
                     power off.",
                    vm.name
                )));
            }
            _ => {}
        }

        let mode = if hard { "hard" } else { "soft" };
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "stop".to_string(),
            vm.vmx_path.clone(),
            mode.to_string(),
        ];
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_stop_seconds),
                "vm_stop",
            )
            .await;
        let output = match output {
            Ok(output) => output,
            Err(err) => {
                self.invalidate_power(&vm.vmx_path).await;
                return Err(err);
            }
        };
        if !output.success() {
            self.invalidate_power(&vm.vmx_path).await;
            return Err(VmError::command_failed("vm_stop", output.detail()));
        }
        self.commit_power(&vm.vmx_path, VmPowerState::Off).await;
        Ok(format!(
            "VM '{}' stopped ({}).{}",
            vm.name,
            mode,
            if hard {
                ""
            } else {
                " Guest shutdown completed."
            }
        ))
    }

    pub async fn restart(
        &self,
        mode: RestartMode,
        wait_for_tools_seconds: Option<u64>,
    ) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let state = self.power_state_for(&vm.vmx_path).await;
        match state {
            VmPowerState::Off => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is powered off. Call vm_start instead.",
                    vm.name
                )));
            }
            VmPowerState::Suspended => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is suspended. Call vm_start to resume it, then vm_restart.",
                    vm.name
                )));
            }
            VmPowerState::Paused if mode == RestartMode::Soft => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is paused; a soft reset needs a running guest. Use mode=hard, or call \
                     vm_resume first.",
                    vm.name
                )));
            }
            _ => {}
        }

        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "reset".to_string(),
            vm.vmx_path.clone(),
            mode.as_vmrun().to_string(),
        ];
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_start_seconds),
                "vm_restart",
            )
            .await;
        let output = match output {
            Ok(output) => output,
            Err(err) => {
                self.invalidate_power(&vm.vmx_path).await;
                return Err(err);
            }
        };
        if !output.success() {
            self.invalidate_power(&vm.vmx_path).await;
            return Err(VmError::command_failed("vm_restart", output.detail()));
        }
        self.commit_power(&vm.vmx_path, VmPowerState::Running).await;
        self.note_boot_started(&vm.vmx_path).await;
        let boot = self
            .boot_status_after_wait(&vm, wait_for_tools_seconds)
            .await;
        Ok(format!(
            "VM '{}' restarted ({}). Power state: running.{boot}",
            vm.name,
            mode.label()
        ))
    }

    pub async fn pause(&self) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let state = self.power_state_for(&vm.vmx_path).await;
        match state {
            VmPowerState::Off => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is powered off. Call vm_start first.",
                    vm.name
                )));
            }
            VmPowerState::Suspended => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is suspended, not running.",
                    vm.name
                )));
            }
            _ => {}
        }

        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "pause".to_string(),
            vm.vmx_path.clone(),
        ];
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_pause_resume_seconds),
                "vm_pause",
            )
            .await;
        let output = match output {
            Ok(output) => output,
            Err(err) => {
                self.invalidate_power(&vm.vmx_path).await;
                return Err(err);
            }
        };
        if !output.success() {
            self.invalidate_power(&vm.vmx_path).await;
            return Err(VmError::command_failed("vm_pause", output.detail()));
        }
        self.commit_power(&vm.vmx_path, VmPowerState::Paused).await;
        Ok(format!(
            "VM '{}' paused. The entire VM is frozen (guest, tools, all devices). Call vm_resume \
             to continue.",
            vm.name
        ))
    }

    pub async fn resume(&self) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let state = self.power_state_for(&vm.vmx_path).await;
        match state {
            VmPowerState::Off => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is powered off. Call vm_start, not vm_resume.",
                    vm.name
                )));
            }
            VmPowerState::Suspended => {
                return Err(VmError::Refused(format!(
                    "VM '{}' is suspended. Call vm_start to resume it.",
                    vm.name
                )));
            }
            _ => {}
        }

        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "unpause".to_string(),
            vm.vmx_path.clone(),
        ];
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_pause_resume_seconds),
                "vm_resume",
            )
            .await;
        let output = match output {
            Ok(output) => output,
            Err(err) => {
                self.invalidate_power(&vm.vmx_path).await;
                return Err(err);
            }
        };
        if !output.success() {
            self.invalidate_power(&vm.vmx_path).await;
            return Err(VmError::command_failed("vm_resume", output.detail()));
        }
        self.commit_power(&vm.vmx_path, VmPowerState::Running).await;
        let stale_note = if state == VmPowerState::Running {
            " The cached state said 'running'; the unpause was still accepted, so it was likely \
             paused outside this server."
        } else {
            ""
        };
        Ok(format!("VM '{}' resumed.{stale_note}", vm.name))
    }

    // ═══════════════════════════════════════════════════════════════
    //  SNAPSHOTS
    // ═══════════════════════════════════════════════════════════════

    pub async fn list_snapshots(&self, show_tree: bool) -> Result<SnapshotList, VmError> {
        let vm = self.require_active().await?;
        let mut args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "listSnapshots".to_string(),
            vm.vmx_path.clone(),
        ];
        if show_tree {
            args.push("showTree".to_string());
        }
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_list_seconds.max(15)),
                "vm_snapshot_list",
            )
            .await?;
        if !output.success() {
            return Err(VmError::command_failed("vm_snapshot_list", output.detail()));
        }
        let names = types::parse_snapshot_names(&output.stdout);
        let tree = show_tree.then(|| output.stdout.trim().to_string());
        Ok(SnapshotList { names, tree })
    }

    pub async fn create_snapshot(&self, name: &str) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let name = validated_snapshot_name(name)?;
        let prior_state = self.power_state_for(&vm.vmx_path).await;
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "snapshot".to_string(),
            vm.vmx_path.clone(),
            name.clone(),
        ];
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_snapshot_create_seconds),
                "vm_snapshot_create",
            )
            .await?;
        if !output.success() {
            return Err(snapshot_failure(
                "vm_snapshot_create",
                &vm,
                prior_state,
                output.detail(),
            ));
        }
        let after_state = self.power_state_for(&vm.vmx_path).await;
        let unexpected_start = matches!(prior_state, VmPowerState::Off | VmPowerState::Suspended)
            && after_state == VmPowerState::Running;
        let stop_result = if unexpected_start {
            // Workstation 17 can power an offline VM on around snapshot
            // creation. Restore the requested post-operation state instead of
            // leaving a snapshot of an off VM as a running VM.
            Some(self.stop(true).await)
        } else {
            None
        };
        self.focus_or_reopen_workstation_tab(&vm, true).await;
        let mut message = format!(
            "Snapshot '{name}' created on VM '{}'.{}",
            vm.name,
            if prior_state == VmPowerState::Running {
                " The snapshot includes the running-memory state."
            } else {
                ""
            }
        );
        if unexpected_start {
            match stop_result {
                Some(Ok(_)) => message.push_str(
                    " WARNING: VMware powered the VM on unexpectedly after the snapshot; it was \
                     stopped again to preserve the pre-snapshot power state.",
                ),
                Some(Err(err)) => message.push_str(&format!(
                    " WARNING: VMware powered the VM on unexpectedly after the snapshot, and the \
                     corrective stop failed: {err}. Stop it manually."
                )),
                None => {}
            }
        }
        Ok(message)
    }

    pub async fn restore_snapshot(
        &self,
        name: &str,
        auto_start: bool,
        wait_for_tools_seconds: Option<u64>,
    ) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let name = validated_snapshot_name(name)?;
        let prior_state = self.power_state_for(&vm.vmx_path).await;
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "revertToSnapshot".to_string(),
            vm.vmx_path.clone(),
            name.clone(),
        ];
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_snapshot_restore_seconds),
                "vm_snapshot_restore",
            )
            .await?;
        if !output.success() {
            return Err(snapshot_failure(
                "vm_snapshot_restore",
                &vm,
                prior_state,
                output.detail(),
            ));
        }

        // Restore rewinds disk and memory state: all cached state is void.
        self.reset_cache().await;
        let state = self.power_state_for(&vm.vmx_path).await;

        let mut message = format!("Snapshot '{name}' restored on VM '{}'.", vm.name);
        match state {
            VmPowerState::Running => {
                message.push_str(" VM is running.");
                message.push_str(
                    &self
                        .boot_status_after_wait(&vm, wait_for_tools_seconds)
                        .await,
                );
            }
            VmPowerState::Paused => {
                message.push_str(" VM is paused; call vm_resume.");
            }
            VmPowerState::Off | VmPowerState::Suspended if auto_start => {
                match self.launch(&vm, None).await {
                    Ok(info) => {
                        self.note_boot_started(&vm.vmx_path).await;
                        message.push_str(&format!(
                            " VM was {state}; started automatically ({}; {}).",
                            if info.headless {
                                "headless/nogui"
                            } else {
                                "GUI"
                            },
                            info.reason
                        ));
                        message.push_str(
                            &self
                                .boot_status_after_wait(&vm, wait_for_tools_seconds)
                                .await,
                        );
                    }
                    Err(err) => {
                        message.push_str(&format!(
                            " VM is {state}; auto-start failed: {err}. Call vm_start."
                        ));
                    }
                }
            }
            _ => {
                message.push_str(&format!(" VM is {state}. Call vm_start to power it on."));
            }
        }
        self.focus_or_reopen_workstation_tab(&vm, true).await;
        Ok(message)
    }

    pub async fn delete_snapshot(
        &self,
        name: &str,
        delete_children: bool,
    ) -> Result<String, VmError> {
        let vm = self.require_active().await?;
        let name = validated_snapshot_name(name)?;
        let snapshots = self.list_snapshots(false).await?;
        check_delete_guards(&vm.name, &name, &snapshots.names, &vm.snapshot_policy)?;

        let mut args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "deleteSnapshot".to_string(),
            vm.vmx_path.clone(),
            name.clone(),
        ];
        if delete_children {
            args.push("andDeleteChildren".to_string());
        }
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_snapshot_delete_seconds),
                "vm_snapshot_delete",
            )
            .await?;
        if !output.success() {
            let detail = output.detail();
            // VMware sometimes reports "Cannot read the virtual machine
            // configuration file" while the snapshot was actually removed
            // (observed on offline encrypted VMs). Verify before failing.
            let removed = self
                .list_snapshots(false)
                .await
                .map(|list| !list.names.iter().any(|existing| existing == &name))
                .unwrap_or(false);
            if !removed {
                return Err(VmError::command_failed("vm_snapshot_delete", detail));
            }
            self.focus_or_reopen_workstation_tab(&vm, true).await;
            return Ok(format!(
                "Snapshot '{name}' deleted from VM '{}' ({}). VMware reported a spurious error \
                 (\"{detail}\"), but a follow-up list confirms the snapshot is gone.",
                vm.name,
                if delete_children {
                    "children deleted too"
                } else {
                    "children preserved"
                }
            ));
        }
        self.focus_or_reopen_workstation_tab(&vm, true).await;
        Ok(format!(
            "Snapshot '{name}' deleted from VM '{}' ({}).",
            vm.name,
            if delete_children {
                "children deleted too"
            } else {
                "children preserved"
            }
        ))
    }

    /// Workstation closes a powered-off VM's tab when vmrun mutates snapshots.
    /// Re-open it with `vmware.exe <vmx>` (no `-x`) when the UI is running and
    /// the per-VM `RestoreTab` option is set.
    ///
    /// Do not reopen a tab for a non-running VM: Workstation 17 has been
    /// observed to power an offline VM on while opening its snapshot tab, which
    /// turns a requested offline snapshot/delete into an unexpected boot. The
    /// caller can open the tab manually; power state correctness wins over tab
    /// convenience here.
    async fn focus_or_reopen_workstation_tab(&self, vm: &ActiveVm, respect_restore_setting: bool) {
        if respect_restore_setting && !vm.restore_tab {
            return;
        }
        if self.power_state_for(&vm.vmx_path).await != VmPowerState::Running {
            debug!(
                vm = %vm.name,
                "skipping Workstation tab reopen for a non-running VM to avoid an unexpected power-on"
            );
            return;
        }
        if !is_process_running("vmware.exe") {
            return;
        }
        let Some(ui) = self.vmware_ui.clone() else {
            debug!(vm = %vm.name, "tab restore skipped: vmware.exe not found");
            return;
        };
        let vmx = vm.vmx_path.clone();
        let vm_name = vm.name.clone();
        // Use std::process::Command on a blocking thread: a helper instance of
        // vmware.exe hands the open request to the running Workstation and
        // exits. No need to wait for it.
        let spawned = tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(&ui);
            command
                .arg(&vmx)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.creation_flags(CREATE_NO_WINDOW);
            }
            command.output()
        })
        .await;
        match spawned {
            Ok(Ok(output)) => {
                debug!(
                    vm = %vm_name,
                    status = %output.status,
                    stdout = %String::from_utf8_lossy(&output.stdout).trim(),
                    stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                    "vmware.exe tab-restore helper finished"
                );
            }
            Ok(Err(err)) => {
                debug!(vm = %vm_name, %err, "failed to restore Workstation tab");
            }
            Err(err) => {
                debug!(vm = %vm_name, %err, "tab-restore task failed");
            }
        }
    }

    // ═══════════════════════════════════════════════════════════════
    //  SCREENSHOT
    // ═══════════════════════════════════════════════════════════════

    /// Capture the guest display via `vmrun captureScreen`. Works for encrypted
    /// VMs too when the VM password is configured (unlike windbg-mcp, which
    /// refuses them). The PNG is saved to disk and a downscaled JPEG is
    /// returned for the model to inspect.
    pub async fn capture_screenshot(
        &self,
        output_path: Option<&str>,
        max_width: Option<u32>,
    ) -> Result<Screenshot, VmError> {
        let vm = self.require_active().await?;
        let state = self.power_state_for(&vm.vmx_path).await;
        if !matches!(state, VmPowerState::Running | VmPowerState::Paused) {
            return Err(VmError::Refused(format!(
                "VM '{}' is {state}. Power it on with vm_start before taking a screenshot.",
                vm.name
            )));
        }
        let path = match output_path.map(str::trim).filter(|p| !p.is_empty()) {
            Some(path) => PathBuf::from(expand_env_vars(path)),
            None => default_screenshot_path(&vm.name),
        };
        let is_png = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
        if !is_png {
            return Err(VmError::Other(format!(
                "Screenshot output path must end in .png (got '{}').",
                path.display()
            )));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await.map_err(|err| {
                VmError::Other(format!(
                    "Could not create screenshot directory '{}': {err}",
                    parent.display()
                ))
            })?;
        }
        // A stale file would mask a failed capture.
        let _ = tokio::fs::remove_file(&path).await;

        // PrintWindow captures are DPI-sensitive. When Workstation is on a
        // secondary monitor, its physical window can be larger than the
        // virtualized rectangle a non-DPI-aware caller sees; host capture is
        // therefore attempted first there, with guest capture as fallback.
        let host_first = matches!(workstation_window_on_primary_monitor(), Ok(false));
        let (source, fallback_reason) = if host_first {
            match self.capture_host_png(&vm, &path).await {
                Ok(()) => ("host Workstation window (secondary monitor)", None),
                Err(host_err) => {
                    let host_reason = host_err.to_string();
                    debug!(
                        vm = %vm.name,
                        %host_reason,
                        "host Workstation capture failed on a secondary monitor; trying guest capture"
                    );
                    let _ = tokio::fs::remove_file(&path).await;
                    match self.capture_guest_png(&vm, &path).await {
                        Ok(()) => (
                            "guest (vmrun captureScreen)",
                            Some(format!(
                                "Host Workstation capture failed first: {host_reason}"
                            )),
                        ),
                        Err(guest_err) => {
                            return Err(VmError::Other(format!(
                                "Host Workstation capture failed: {host_reason}. Guest capture \
                                 fallback failed: {guest_err}."
                            )));
                        }
                    }
                }
            }
        } else {
            match self.capture_guest_png(&vm, &path).await {
                Ok(()) => ("guest (vmrun captureScreen)", None),
                Err(err) => {
                    let reason = err.to_string();
                    debug!(
                        vm = %vm.name,
                        %reason,
                        "guest captureScreen failed; falling back to host Workstation window capture"
                    );
                    match self.capture_host_png(&vm, &path).await {
                        Ok(()) => ("host Workstation window", Some(reason)),
                        Err(host_err) => {
                            return Err(VmError::Other(format!(
                                "Guest screenshot failed: {reason}. Host-side fallback failed: \
                                 {host_err}. Ensure VMware Workstation is running with this VM's \
                                 GUI tab open, or configure GuestUsername/GuestPassword (and the \
                                 guest blank-password policy) for guest capture."
                            )));
                        }
                    }
                }
            }
        };

        let png_bytes = tokio::fs::read(&path).await.map_err(|err| {
            VmError::Other(format!(
                "Screenshot file '{}' is missing or unreadable: {err}. Check that the path is \
                 writable by the host.",
                path.display()
            ))
        })?;
        let source_bytes = png_bytes.len() as u64;
        if source_bytes == 0 {
            return Err(VmError::Other(format!(
                "The screenshot file '{}' is empty. The guest display may be unavailable; retry \
                 in a few seconds.",
                path.display()
            )));
        }

        let width_limit = max_width.unwrap_or(1280).clamp(320, 4096);
        let (image, mime_type, width, height) =
            tokio::task::spawn_blocking(move || encode_for_model(png_bytes, width_limit))
                .await
                .map_err(|err| VmError::Other(format!("screenshot encoding task failed: {err}")))?;

        Ok(Screenshot {
            saved_path: path,
            image,
            mime_type,
            width,
            height,
            source_bytes,
            source,
            fallback_reason,
        })
    }

    /// Host-side Workstation window capture. Focuses or reopens the active
    /// VM's tab first so the window does not show a different VM.
    async fn capture_host_png(&self, vm: &ActiveVm, path: &Path) -> Result<(), VmError> {
        let _ = tokio::fs::remove_file(path).await;
        self.focus_or_reopen_workstation_tab(vm, false).await;
        tokio::time::sleep(Duration::from_millis(2000)).await;
        let capture_path = path.to_path_buf();
        match tokio::task::spawn_blocking(move || capture_workstation_window_to_png(&capture_path))
            .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => Err(VmError::Other(format!(
                "Host-side Workstation window capture failed: {err}"
            ))),
            Err(join_err) => Err(VmError::Other(format!(
                "Host-side Workstation capture task failed: {join_err}."
            ))),
        }
    }

    /// Guest-side capture via `vmrun captureScreen`. The caller falls back to
    /// a host window capture when this fails (no Tools, recovery screen,
    /// empty-password guest auth, ...).
    async fn capture_guest_png(&self, vm: &ActiveVm, path: &Path) -> Result<(), VmError> {
        if vm.guest_username.trim().is_empty() {
            return Err(VmError::Other(format!(
                "GuestUsername is not configured for VM '{}'",
                vm.name
            )));
        }
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "captureScreen".to_string(),
            vm.vmx_path.clone(),
            path.to_string_lossy().to_string(),
        ];
        let output = self
            .vmrun
            .run(
                vm.password(),
                &args,
                secs(vm.timeouts.vm_screenshot_seconds),
                "vm_screenshot",
            )
            .await?;
        if !output.success() {
            return Err(VmError::command_failed("vm_screenshot", output.detail()));
        }
        let metadata = tokio::fs::metadata(path).await.map_err(|err| {
            VmError::Other(format!(
                "vmrun reported success but '{}' is missing or unreadable: {err}",
                path.display()
            ))
        })?;
        if metadata.len() == 0 {
            return Err(VmError::Other(format!(
                "vmrun produced an empty screenshot file '{}'",
                path.display()
            )));
        }
        Ok(())
    }

    // ═══════════════════════════════════════════════════════════════
    //  STATUS REPORTING
    // ═══════════════════════════════════════════════════════════════

    pub async fn tools_state(&self) -> ToolsState {
        let Some(vm) = self.active_vm().await else {
            return ToolsState::Unknown;
        };
        {
            let cache = self.cache.lock().await;
            if let Some(at) = cache.tools_at
                && at.elapsed() < TOOLS_CACHE_TTL
            {
                return cache.tools;
            }
            if self.vmrun.is_busy() {
                return cache.tools;
            }
        }

        if self.power_state_for(&vm.vmx_path).await != VmPowerState::Running {
            return ToolsState::Unknown;
        }

        let state = self.probe_tools_state(&vm).await;
        self.cache_tools_state(&vm, state).await;
        state
    }

    async fn boot_status_line(
        &self,
        vm: &ActiveVm,
        power: VmPowerState,
        tools: ToolsState,
    ) -> String {
        if power != VmPowerState::Running {
            return "n/a (VM not running)".to_string();
        }
        let grace = vm.timeouts.boot_grace_seconds;
        match (tools, self.boot_age_seconds(&vm.vmx_path).await) {
            (ToolsState::Running, _) => "running (guest booted successfully)".to_string(),
            (ToolsState::NotRunning, Some(age)) if age >= grace => format!(
                "NOT RUNNING ({age}s since start, grace {grace}s) — SUSPECTED BOOT ANOMALY: \
                 Windows Startup Repair, a BSOD, a stalled boot, or the VMware Tools service is \
                 stopped. Call vm_screenshot to inspect the display; restore a known-good snapshot \
                 if the guest is stuck."
            ),
            (ToolsState::NotRunning, Some(age)) => {
                format!("booting ({age}s since start; grace {grace}s)")
            }
            (ToolsState::NotRunning, None) => "NOT RUNNING — possible boot anomaly (the VM was \
                 already running when this server started, or the boot watch expired). Call \
                 vm_screenshot to inspect the display."
                .to_string(),
            (ToolsState::Unknown, Some(age)) => format!(
                "unknown (checkToolsState failed; {age}s since start). Call vm_screenshot to \
                 inspect the display."
            ),
            (ToolsState::Unknown, None) => "unknown (checkToolsState failed or vmrun busy). Call \
                 vm_screenshot to inspect the display."
                .to_string(),
        }
    }

    pub async fn vm_list_text(&self) -> String {
        let active = self.active_vm().await;
        let cached_power = self.cached_power().await;
        let running = match self.running_vmx_paths().await {
            Ok(running) => Some(running),
            Err(err) => {
                debug!(%err, "vm_list: power state unavailable");
                None
            }
        };

        let mut out = String::new();
        out.push_str(&format!(
            "Configured VMs ({})  [vmrun: {}]\n",
            self.config.vm.instances.len(),
            self.vmrun.path().display()
        ));

        if self.config.vm.instances.is_empty() {
            out.push_str(
                "  (none) — use vm_set_target with an absolute .vmx path, or add instances under \
                 Vm:Instances.\n",
            );
        }

        for vm in &self.config.vm.instances {
            let is_active = active.as_ref().is_some_and(|a| {
                normalize_vmx_path(&a.vmx_path) == normalize_vmx_path(&vm.vmx_path)
            });
            let power = state_from_running(&vm.vmx_path, running.as_ref(), is_active, cached_power);
            let guest = vm.guest_settings(&self.config.guest);
            let policy = vm.snapshot_policy(&self.config.security);
            let encrypted = vmx_is_encrypted(&vm.vmx_path).unwrap_or(!vm.vm_password.is_empty());

            out.push_str(&format!(
                "  {} {}  [{power}]{}",
                if is_active { "*" } else { " " },
                vm.name,
                if is_active { "  <- active" } else { "" }
            ));
            out.push('\n');
            out.push_str(&format!("      vmx: {}\n", vm.vmx_path));
            out.push_str(&format!(
                "      guest: {}{} | agent port {}\n",
                if vm.guest_username.is_empty() {
                    "(user not set)"
                } else {
                    vm.guest_username.as_str()
                },
                match (encrypted, vm.vm_password.is_empty()) {
                    (false, _) => "",
                    (true, false) => " | encrypted VM",
                    (true, true) => " | encrypted VM (VmPassword missing!)",
                },
                guest.agent_port
            ));
            let kdnet = vm
                .kdnet
                .as_ref()
                .map(|kd| {
                    format!(
                        "port {}",
                        if kd.port == 0 {
                            "(not set)".to_string()
                        } else {
                            kd.port.to_string()
                        }
                    )
                })
                .unwrap_or_else(|| "not configured".to_string());
            out.push_str(&format!("      kdnet: {kdnet}\n"));
            out.push_str(&format!(
                "      headless default: {} | snapshots: delete={}, protect-last={}, protected={}, \
                 default={}\n",
                if vm.headless { "yes" } else { "no" },
                if policy.delete_enabled { "on" } else { "off" },
                if policy.prevent_last_snapshot_deletion {
                    "on"
                } else {
                    "off"
                },
                policy.protected_snapshots.len(),
                if policy.default_snapshot_name.is_empty() {
                    "(none)".to_string()
                } else {
                    format!("\"{}\"", policy.default_snapshot_name)
                }
            ));
        }

        if let Some(active) = &active
            && !active.configured
        {
            let power = state_from_running(&active.vmx_path, running.as_ref(), true, cached_power);
            out.push_str(&format!(
                "\nActive ad-hoc target: '{}' ({}.)\n",
                active.name, active.vmx_path
            ));
            out.push_str(&format!("  power: {power}\n"));
        }
        if running.is_none() {
            out.push_str(
                "\n(power state unavailable: 'vmrun list' failed or timed out; retry shortly.)\n",
            );
        }
        if active.is_none() {
            out.push_str(
                "\nNo active VM. Use vm_select <name> for a configured VM or vm_set_target with a \
                 .vmx path.\n",
            );
        }
        out.trim_end().to_string()
    }

    pub async fn system_state_text(&self) -> String {
        let active = self.active_vm().await;
        let mut out = String::new();
        out.push_str("# ntwork-mcp system state\n");
        out.push_str(
            "VM lifecycle, snapshots, guest command/file operations, user-mode debugging through \
             x64dbg + x64dbg-mcp, and KDNET kernel debugging through an isolated DbgEng worker.\n",
        );
        if let Some(path) = &self.config_path {
            out.push_str(&format!("Config: {}\n", path.display()));
        }
        out.push_str(&format!("vmrun: {}\n", self.vmrun.path().display()));
        let umd = &self.config.user_mode_debug;
        out.push_str(&format!(
            "User-mode debug: host x64dbg {} | guest tools {} | launch {} | startup {}s\n",
            if umd.x64dbg_path.trim().is_empty() {
                "(not configured; set UserModeDebug:X64dbgPath)"
            } else {
                umd.x64dbg_path.trim()
            },
            umd.guest_tools_path.trim(),
            umd.launch_mode.trim(),
            umd.startup_timeout_seconds
        ));

        match &active {
            None => out.push_str(
                "Active VM: (none). Configure Vm:Instances or call vm_set_target with a .vmx path.\n",
            ),
            Some(vm) => {
                let power = self.power_state_for(&vm.vmx_path).await;
                let tools = if power == VmPowerState::Running {
                    self.tools_state().await
                } else {
                    ToolsState::Unknown
                };
                out.push_str(&format!(
                    "Active VM: '{}' ({})\n",
                    vm.name,
                    if vm.configured {
                        "configured"
                    } else {
                        "ad-hoc"
                    }
                ));
                out.push_str(&format!("  vmx: {}\n", vm.vmx_path));
                out.push_str(&format!("  power: {power}\n"));
                out.push_str(&format!(
                    "  vmware tools: {}\n",
                    self.boot_status_line(vm, power, tools).await
                ));
                out.push_str(
                    "  display: vm_screenshot is monitor-aware (host-first on a secondary monitor; \
                     guest capture with host fallback); encrypted VMs supported\n",
                );
                out.push_str(&format!(
                    "  encrypted: {} | headless default: {}\n",
                    if vm.is_encrypted() {
                        if vm.vm_password.is_empty() {
                            "yes (VmPassword missing!)"
                        } else {
                            "yes"
                        }
                    } else {
                        "no"
                    },
                    if vm.headless { "yes" } else { "no" }
                ));
                let kdnet = vm
                    .kdnet
                    .as_ref()
                    .map(|kd| {
                        format!(
                            "port {}{}",
                            if kd.port == 0 {
                                "(not set)".to_string()
                            } else {
                                kd.port.to_string()
                            },
                            if kd.key.is_empty() {
                                ""
                            } else {
                                " (key configured)"
                            }
                        )
                    })
                    .unwrap_or_else(|| "not configured".to_string());
                out.push_str(&format!("  kdnet: {kdnet}\n"));
                out.push_str(&format!(
                    "  guest: user={} | agent port={} | agent URL={}\n",
                    if vm.guest_username.is_empty() {
                        "(not set)"
                    } else {
                        vm.guest_username.as_str()
                    },
                    vm.guest.agent_port,
                    if vm.guest.agent_base_url.is_empty() {
                        "auto (guest IP)".to_string()
                    } else {
                        vm.guest.agent_base_url.clone()
                    }
                ));
                let policy = &vm.snapshot_policy;
                out.push_str(&format!(
                    "  snapshots: delete={}, protect-last={}, protected={}, default={}\n",
                    if policy.delete_enabled { "enabled" } else { "disabled" },
                    if policy.prevent_last_snapshot_deletion {
                        "on"
                    } else {
                        "off"
                    },
                    if policy.protected_snapshots.is_empty() {
                        "(none)".to_string()
                    } else {
                        policy.protected_snapshots.join(", ")
                    },
                    if policy.default_snapshot_name.is_empty() {
                        "(none)".to_string()
                    } else {
                        format!("\"{}\"", policy.default_snapshot_name)
                    }
                ));
                out.push_str(&format!(
                    "  timeouts: start={}s stop={}s pause/resume={}s snap-create={}s \
                     snap-restore={}s snap-delete={}s screenshot={}s tools-wait={}s \
                     boot-grace={}s desktop-settle={}s\n",
                    vm.timeouts.vm_start_seconds,
                    vm.timeouts.vm_stop_seconds,
                    vm.timeouts.vm_pause_resume_seconds,
                    vm.timeouts.vm_snapshot_create_seconds,
                    vm.timeouts.vm_snapshot_restore_seconds,
                    vm.timeouts.vm_snapshot_delete_seconds,
                    vm.timeouts.vm_screenshot_seconds,
                    vm.timeouts.tools_wait_seconds,
                    vm.timeouts.boot_grace_seconds,
                    vm.timeouts.desktop_settle_seconds,
                ));
            }
        }

        out.push_str(&format!(
            "Configured VMs ({}): {}\n",
            self.config.vm.instances.len(),
            self.available_names()
        ));
        out.push_str(
            "Next: vm_list (all targets) | vm_start/vm_stop/vm_restart | vm_snapshot_list",
        );
        out
    }
}

fn resolve_vmware_ui(config: &AppConfig) -> Option<PathBuf> {
    let configured = config.vm.vmware_ui_path.trim();
    if !configured.is_empty() {
        let path = PathBuf::from(expand_env_vars(configured));
        if path.is_file() {
            return Some(path);
        }
        debug!(
            path = %path.display(),
            "configured VmwareUiPath not found; falling back to VmrunPath directory"
        );
    }
    if let Some(dir) = Path::new(&config.vm.vmrun_path).parent() {
        let path = dir.join("vmware.exe");
        if path.is_file() {
            return Some(path);
        }
    }
    for candidate in [
        r"C:\Program Files (x86)\VMware\VMware Workstation\vmware.exe",
        r"C:\Program Files\VMware\VMware Workstation\vmware.exe",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

struct LaunchInfo {
    headless: bool,
    reason: &'static str,
}

fn guidance_for(power: VmPowerState) -> &'static str {
    match power {
        VmPowerState::Off => "Call vm_start to power it on.",
        VmPowerState::Running => "Ready for VM and snapshot operations.",
        VmPowerState::Paused => "Call vm_resume to continue it.",
        VmPowerState::Suspended => "Call vm_start to resume it.",
        VmPowerState::Unknown => "Call get_system_state to re-check it.",
    }
}

fn state_from_running(
    vmx_path: &str,
    running: Option<&HashSet<String>>,
    is_active: bool,
    cached_active_power: VmPowerState,
) -> VmPowerState {
    if is_active && cached_active_power == VmPowerState::Paused {
        return VmPowerState::Paused;
    }
    match running {
        None => {
            if is_active {
                cached_active_power
            } else {
                VmPowerState::Unknown
            }
        }
        Some(running) => {
            if running.contains(&normalize_vmx_path(vmx_path)) {
                VmPowerState::Running
            } else if vm_is_suspended(vmx_path) {
                VmPowerState::Suspended
            } else {
                VmPowerState::Off
            }
        }
    }
}

fn vm_is_suspended(vmx_path: &str) -> bool {
    let path = Path::new(vmx_path);
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    path.parent()
        .map(|dir| dir.join(format!("{stem}.vmss")).is_file())
        .unwrap_or(false)
}

fn secs(value: u64) -> Duration {
    Duration::from_secs(value.max(1))
}

fn default_screenshot_path(vm_name: &str) -> PathBuf {
    let safe_name: String = vm_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    std::env::temp_dir()
        .join("ntwork-mcp")
        .join("screenshots")
        .join(format!("{safe_name}-{stamp}.png"))
}

/// Downscale the PNG and encode it as JPEG so the image fits comfortably in
/// model context. Falls back to the original PNG if decoding/encoding fails.
fn encode_for_model(png: Vec<u8>, max_width: u32) -> (Vec<u8>, &'static str, u32, u32) {
    let processed = (|| {
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png).ok()?;
        let image = if image.width() > max_width {
            image.resize(max_width, u32::MAX, image::imageops::FilterType::Lanczos3)
        } else {
            image
        };
        let rgb = image.to_rgb8();
        let (width, height) = rgb.dimensions();
        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 82);
        encoder.encode_image(&rgb).ok()?;
        Some((jpeg, "image/jpeg", width, height))
    })();
    processed.unwrap_or((png, "image/png", 0, 0))
}

/// Turn the well-known "running encrypted VM" snapshot refusal into concrete
/// instructions. VMware VIX supports snapshots of encrypted VMs only while
/// they are powered off.
fn snapshot_failure(
    operation: &str,
    vm: &ActiveVm,
    prior_power: VmPowerState,
    detail: String,
) -> VmError {
    if vm.is_encrypted()
        && prior_power == VmPowerState::Running
        && is_encrypted_vm_auth_failure(&detail)
    {
        return VmError::Other(format!(
            "{operation} failed: VMware VIX cannot perform snapshot operations on a RUNNING \
             encrypted VM (known limitation). Workaround: 1) vm_stop hard=true (or soft), 2) run \
             {operation} while the VM is powered off, 3) vm_start. VMware Workstation's Snapshot \
             Manager GUI may also work. Raw error: {detail}"
        ));
    }
    VmError::command_failed(operation, detail)
}

fn check_delete_guards(
    vm_name: &str,
    name: &str,
    existing: &[String],
    policy: &SnapshotPolicy,
) -> Result<(), VmError> {
    if !policy.delete_enabled {
        return Err(VmError::Refused(format!(
            "Snapshot deletion is disabled for VM '{vm_name}'. Set Snapshots.DeleteEnabled=true \
             for this VM in the config file (or Security.SnapshotDeleteEnabled=true globally) to \
             allow it."
        )));
    }
    if policy.is_protected(name) {
        return Err(VmError::Refused(format!(
            "Snapshot '{name}' is protected for VM '{vm_name}'. Remove it from \
             Snapshots.ProtectedSnapshots in the config file to allow deletion."
        )));
    }
    if !existing.iter().any(|snapshot| snapshot == name) {
        let suggestion = existing
            .iter()
            .find(|snapshot| snapshot.eq_ignore_ascii_case(name))
            .map(|snapshot| format!(" Did you mean '{snapshot}' (case differs)?"))
            .unwrap_or_default();
        return Err(VmError::Other(format!(
            "Snapshot '{name}' not found on VM '{vm_name}'. Available snapshots: {}.{suggestion}",
            if existing.is_empty() {
                "(none)".to_string()
            } else {
                existing.join(", ")
            }
        )));
    }
    if policy.prevent_last_snapshot_deletion && existing.len() <= 1 {
        return Err(VmError::Refused(format!(
            "Snapshot '{name}' is the LAST snapshot on VM '{vm_name}'. Deleting it would leave no \
             recovery point. Set Snapshots.PreventLastSnapshotDeletion=false for this VM to \
             override (not recommended)."
        )));
    }
    Ok(())
}

fn validated_snapshot_name(name: &str) -> Result<String, VmError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(VmError::Other(
            "Snapshot name must not be empty.".to_string(),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(VmError::Other(
            "Snapshot name must not contain control characters (newlines, tabs, NUL).".to_string(),
        ));
    }
    if name.chars().count() > 200 {
        return Err(VmError::Other(
            "Snapshot name is too long (maximum 200 characters).".to_string(),
        ));
    }
    Ok(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_name_validation() {
        assert!(validated_snapshot_name("  clean  ").unwrap() == "clean");
        assert!(validated_snapshot_name("").is_err());
        assert!(validated_snapshot_name("bad\nname").is_err());
        assert!(validated_snapshot_name(&"x".repeat(201)).is_err());
    }

    #[test]
    fn suspended_detection_uses_vmss_beside_vmx() {
        let dir = std::env::temp_dir().join(format!(
            "ntwork-mcp-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let vmx = dir.join("Test.vmx");
        std::fs::write(&vmx, "").unwrap();
        assert!(!vm_is_suspended(vmx.to_str().unwrap()));
        std::fs::write(dir.join("Test.vmss"), "").unwrap();
        assert!(vm_is_suspended(vmx.to_str().unwrap()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn policy(delete_enabled: bool, protected: &[&str], prevent_last: bool) -> SnapshotPolicy {
        SnapshotPolicy {
            delete_enabled,
            protected_snapshots: protected.iter().map(|s| s.to_string()).collect(),
            prevent_last_snapshot_deletion: prevent_last,
            default_snapshot_name: String::new(),
        }
    }

    #[test]
    fn delete_guards_block_disabled_protected_and_missing() {
        let names = vec!["a".to_string(), "b".to_string()];
        assert!(
            check_delete_guards("VM", "a", &names, &policy(false, &[], true))
                .unwrap_err()
                .to_string()
                .contains("disabled")
        );
        assert!(
            check_delete_guards("VM", "a", &names, &policy(true, &["A"], true))
                .unwrap_err()
                .to_string()
                .contains("protected")
        );
        let err = check_delete_guards("VM", "c", &names, &policy(true, &[], true))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found") && err.contains("a, b"), "{err}");
        assert!(check_delete_guards("VM", "a", &names, &policy(true, &[], true)).is_ok());
    }

    #[test]
    fn delete_guard_blocks_last_snapshot() {
        let names = vec!["only".to_string()];
        let err = check_delete_guards("VM", "only", &names, &policy(true, &[], true))
            .unwrap_err()
            .to_string();
        assert!(err.contains("LAST"), "{err}");
        assert!(check_delete_guards("VM", "only", &names, &policy(true, &[], false)).is_ok());
    }

    #[test]
    fn screenshot_encoding_produces_jpeg() {
        let mut rgb = image::RgbImage::new(8, 6);
        for pixel in rgb.pixels_mut() {
            *pixel = image::Rgb([10, 20, 30]);
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(rgb)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let (encoded, mime, width, height) = encode_for_model(png, 1280);
        assert_eq!(mime, "image/jpeg");
        assert_eq!((width, height), (8, 6));
        assert!(encoded.starts_with(&[0xFF, 0xD8]), "not a JPEG");
    }

    #[test]
    fn default_screenshot_path_is_sanitized() {
        let path = default_screenshot_path("Win 11/Test");
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(path.extension().unwrap().eq_ignore_ascii_case("png"));
        assert!(name.starts_with("Win_11_Test-"), "{name}");
    }

    #[test]
    fn state_from_running_prefers_paused_cache_for_active_vm() {
        let mut running = HashSet::new();
        running.insert(normalize_vmx_path(r"C:\VMs\A.vmx"));
        assert_eq!(
            state_from_running(r"C:\VMs\A.vmx", Some(&running), true, VmPowerState::Paused),
            VmPowerState::Paused
        );
        assert_eq!(
            state_from_running(r"C:\VMs\A.vmx", Some(&running), false, VmPowerState::Paused),
            VmPowerState::Running
        );
        assert_eq!(
            state_from_running(
                r"C:\VMs\B.vmx",
                Some(&running),
                false,
                VmPowerState::Running
            ),
            VmPowerState::Off
        );
        assert_eq!(
            state_from_running(r"C:\VMs\A.vmx", None, false, VmPowerState::Running),
            VmPowerState::Unknown
        );
    }
}
