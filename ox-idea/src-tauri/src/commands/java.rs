//! IPC commands of `ide_host::ops::java` (the shared implementation).

use crate::state::AppState;
use ide_core::{IdeResult, RequestId};
#[allow(unused_imports)]
pub use ide_host::ops::java::*;
use ide_lsp::jdtls::{JavaLaunchInfo, JavaRestartReport};
use ide_run::BuildPolicy;
use std::path::PathBuf;
use tauri::{State, Window};

/// Cancellable with `cancel_request(request)`.
/// Builds according to `policy`, then resolves the runtime (or test)
/// classpath and the JDK of the module at `module` (absolute, or relative to the project root).
/// A module with Kotlin / Groovy / Scala sources is built by its build system, whose class directories come first.
#[tauri::command]
#[specta::specta]
pub async fn java_resolve_launch(
    window: Window,
    state: State<'_, AppState>,
    module: PathBuf,
    test: bool,
    policy: BuildPolicy,
    request: RequestId,
) -> IdeResult<JavaLaunchInfo> {
    ide_host::ops::java::java_resolve_launch(&state.host, window.label(), module, test, policy, request).await
}

/// Port of java-debug's DAP server inside the jdtls serving `module` (started on demand).
#[tauri::command]
#[specta::specta]
pub async fn java_debug_server(window: Window, state: State<'_, AppState>, module: PathBuf) -> IdeResult<u16> {
    ide_host::ops::java::java_debug_server(&state.host, window.label(), module).await
}

/// Manual jdtls restart: saves a corruption snapshot, restarts the server and
/// waits for Java readiness (`ServiceReady` + quiescent import), not just LSP readiness.
#[tauri::command]
#[specta::specta]
pub async fn java_restart(window: Window, state: State<'_, AppState>) -> IdeResult<JavaRestartReport> {
    ide_host::ops::java::java_restart(&state.host, window.label()).await
}

/// Incremental build of the jdtls workspace serving `module` (e.g. before HotSwap).
#[tauri::command]
#[specta::specta]
pub async fn java_build_workspace(
    window: Window,
    state: State<'_, AppState>,
    module: PathBuf,
    request: Option<RequestId>,
) -> IdeResult<ide_lsp::jdtls::JavaBuildStatus> {
    ide_host::ops::java::java_build_workspace(&state.host, window.label(), module, request).await
}

/// Health of the Java service as the shadow compiler sees it: `null` when javac
/// is not installed (no JDK), otherwise a state the status bar may offer a
/// jdtls restart for (`suspect` / `corrupt`).
#[tauri::command]
#[specta::specta]
pub async fn java_shadow_health(
    window: Window,
    state: State<'_, AppState>,
) -> IdeResult<Option<ide_host::JavaShadowHealth>> {
    let project = state.host.project(window.label())?;
    Ok(ide_host::java_shadow::health_of(&project))
}
