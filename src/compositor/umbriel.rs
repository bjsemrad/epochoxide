use super::ipc::{umbriel, umbriel_action, umbriel_output, umbriel_watch};
use super::{transform_name, Compositor, Monitor, Window, WindowRegion, Workspace};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;

/// Umbriel through its own CLI (`umbriel <query> --json`, `umbriel msg <action>`). Window ids are
/// opaque hex strings; workspace ids (`ws-5`) are stable while their index and name (an unnamed
/// workspace is named after its index) shift as workspaces come and go.
pub struct Umbriel;

impl Compositor for Umbriel {
    fn name(&self) -> &'static str {
        "umbriel"
    }

    fn responds(&self) -> bool {
        json(&["outputs", "--json"]).is_some()
    }

    fn windows(&self) -> Option<Vec<Window>> {
        let windows = list(&["windows", "--json"])?;
        let names = workspace_names(&list(&["workspaces", "--json"]).unwrap_or_default());
        Some(windows.iter().map(|w| window_from(w, &names)).collect())
    }

    fn workspaces(&self) -> Option<Vec<Workspace>> {
        Some(
            list(&["workspaces", "--json"])?
                .iter()
                .map(workspace_from)
                .collect(),
        )
    }

    fn set_scale(&self, output: &str, scale: f64) -> Result<()> {
        config_set(&format!("output.{output}.scale"), &scale.to_string())
    }

    fn set_transform(&self, output: &str, transform: &str) -> Result<()> {
        config_set(&format!("output.{output}.transform"), transform)
    }

    fn monitors(&self) -> Option<Vec<Monitor>> {
        Some(
            list(&["outputs", "--json"])?
                .iter()
                .filter(|output| output.get("enabled").and_then(Value::as_bool) != Some(false))
                .map(monitor_from)
                .collect(),
        )
    }

    fn window_regions(&self) -> Option<Vec<WindowRegion>> {
        let windows = list(&["windows", "--json"])?;
        let outputs = list(&["outputs", "--json"]).unwrap_or_default();
        Some(
            windows
                .iter()
                .filter(|w| flag(w, "visible") && !flag(w, "minimized"))
                .map(region_from)
                .filter(|region| region.width > 0 && region.height > 0)
                .filter(|region| on_its_output(region, &outputs))
                .collect(),
        )
    }

    fn focus_window(&self, handle: &str) -> Result<()> {
        umbriel_action(&["window-focus", handle])
    }

    fn close_window(&self, handle: &str) -> Result<()> {
        umbriel_action(&["window-close", handle])
    }

    /// `workspace-switch <name>` finds only workspaces given a name in the config, so unnamed ones
    /// (most of them) go by their current index on their output.
    fn focus_workspace(&self, handle: &str) -> Result<()> {
        let workspaces = list(&["workspaces", "--json"]).unwrap_or_default();
        let args = switch_args(handle, &workspaces);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        umbriel_action(&args)
    }

    fn watch(&self, on_event: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        umbriel_watch(on_event)
    }
}

fn switch_args(handle: &str, workspaces: &[Value]) -> Vec<String> {
    let found = workspaces
        .iter()
        .find(|ws| string(ws, "id").as_deref() == Some(handle))
        .or_else(|| {
            workspaces
                .iter()
                .find(|ws| string(ws, "name").as_deref() == Some(handle))
        });
    let mut args = vec!["workspace-switch".to_string()];
    match found {
        Some(ws) => {
            args.extend(["--index".into(), int(ws, "index").to_string()]);
            if let Some(output) = string(ws, "output").filter(|o| !o.is_empty()) {
                args.extend(["--output".into(), output]);
            }
        }
        None if handle.parse::<u32>().is_ok() => {
            args.extend(["--index".into(), handle.to_string()]);
        }
        None => args.push(handle.to_string()),
    }
    args
}

/// Tiles carry their column and row in the layout (as niri's do), which is what the shell groups
/// a workspace's minimap by; `w` is the tile's width in logical pixels.
fn window_from(window: &Value, names: &HashMap<String, String>) -> Window {
    let workspace = string(window, "workspace").unwrap_or_default();
    Window {
        id: format!("umbriel:{}", string(window, "id").unwrap_or_default()),
        app_id: string(window, "app_id").unwrap_or_default(),
        title: string(window, "title").unwrap_or_default(),
        workspace: names.get(&workspace).cloned().unwrap_or(workspace),
        monitor: string(window, "output").unwrap_or_default(),
        // `focused` is per workspace (the window that takes focus there); `active` is the one
        // with keyboard focus.
        focused: flag(window, "active"),
        floating: flag(window, "floating"),
        x: int(window, "column"),
        y: int(window, "row"),
        width: int(window, "w"),
    }
}

fn workspace_from(workspace: &Value) -> Workspace {
    let id = string(workspace, "id").unwrap_or_default();
    Workspace {
        name: workspace_name(workspace),
        id: format!("umbriel:{id}"),
        monitor: string(workspace, "output").unwrap_or_default(),
        // `active` is shown on its output; `focused` only on the focused output.
        active: flag(workspace, "active"),
        urgent: flag(workspace, "urgent"),
        windows: int(workspace, "window_count").max(0) as u32,
    }
}

fn workspace_name(workspace: &Value) -> String {
    string(workspace, "name")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| int(workspace, "index").to_string())
}

fn workspace_names(workspaces: &[Value]) -> HashMap<String, String> {
    workspaces
        .iter()
        .filter_map(|ws| Some((string(ws, "id")?, workspace_name(ws))))
        .collect()
}

fn config_set(key: &str, value: &str) -> Result<()> {
    let out = umbriel()
        .args(["config", "set", key, value])
        .output()
        .context("running umbriel")?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let said = said.strip_prefix("error: ").unwrap_or(&said).to_string();
    anyhow::bail!("umbriel refused {key} = {value}: {said}")
}

fn monitor_from(output: &Value) -> Monitor {
    let name = string(output, "name").unwrap_or_default();
    let size = output.get("logical_size");
    Monitor {
        id: format!("umbriel:{name}"),
        name,
        width: size.map(|s| int(s, "width")).unwrap_or(0),
        height: size.map(|s| int(s, "height")).unwrap_or(0),
        scale: output.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
        focused: flag(output, "focused"),
        pixel_width: 0,
        pixel_height: 0,
        transform: string(output, "transform")
            .map(|t| transform_name(&t))
            .unwrap_or_default(),
        x: output.get("position").map(|p| int(p, "x")).unwrap_or(0),
        y: output.get("position").map(|p| int(p, "y")).unwrap_or(0),
    }
}

fn region_from(window: &Value) -> WindowRegion {
    WindowRegion {
        id: format!("umbriel:{}", string(window, "id").unwrap_or_default()),
        app_id: string(window, "app_id").unwrap_or_default(),
        title: string(window, "title").unwrap_or_default(),
        monitor: string(window, "output").unwrap_or_default(),
        focused: flag(window, "active"),
        x: int(window, "x"),
        y: int(window, "y"),
        width: int(window, "w"),
        height: int(window, "h"),
    }
}

/// A scrolling workspace reports its off-screen columns as visible too, at coordinates past the
/// output's edge; those cannot be captured.
fn on_its_output(region: &WindowRegion, outputs: &[Value]) -> bool {
    let Some(output) = outputs
        .iter()
        .find(|output| string(output, "name").as_deref() == Some(region.monitor.as_str()))
    else {
        return true;
    };
    let position = output.get("position");
    let size = output.get("logical_size");
    let (ox, oy) = position
        .map(|p| (int(p, "x"), int(p, "y")))
        .unwrap_or((0, 0));
    let (ow, oh) = size
        .map(|s| (int(s, "width"), int(s, "height")))
        .unwrap_or((0, 0));
    if ow <= 0 || oh <= 0 {
        return true;
    }
    region.x < ox + ow
        && region.x + region.width > ox
        && region.y < oy + oh
        && region.y + region.height > oy
}

fn json(args: &[&str]) -> Option<Value> {
    serde_json::from_str(&umbriel_output(args)?).ok()
}

fn list(args: &[&str]) -> Option<Vec<Value>> {
    json(args)?.as_array().cloned()
}

fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn int(value: &Value, key: &str) -> i64 {
    value
        .get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
        .unwrap_or(0)
}

fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Trimmed from `umbriel windows --json` / `workspaces --json` / `outputs --json` (1.1.0).
    fn captured_window() -> Value {
        json!({
            "active": true, "app_id": "com.mitchellh.ghostty", "column": 1, "floating": false,
            "focused": true, "h": 1390, "id": "e0d8cb40b9884ace14d9b25f686229cb",
            "minimized": false, "output": "eDP-1", "row": 0, "title": "thor: epoch",
            "visible": true, "w": 2120, "workspace": "ws-5", "x": 20, "y": 41
        })
    }

    fn captured_workspaces() -> Vec<Value> {
        vec![
            json!({ "active": false, "focused": false, "id": "ws-1", "index": 1, "name": "1",
                    "named": false, "output": "eDP-1", "urgent": false, "window_count": 2 }),
            json!({ "active": true, "focused": true, "id": "ws-5", "index": 4, "name": "4",
                    "named": false, "output": "eDP-1", "urgent": false, "window_count": 1 }),
        ]
    }

    fn captured_output() -> Value {
        json!({
            "enabled": true, "focused": true, "logical_size": { "height": 1440, "width": 2160 },
            "name": "eDP-1", "position": { "x": 0, "y": 0 }, "scale": 1.3333330154418945
        })
    }

    #[test]
    fn a_window_is_listed_under_its_workspace_name_not_its_id() {
        let names = workspace_names(&captured_workspaces());
        let window = window_from(&captured_window(), &names);
        assert_eq!(window.id, "umbriel:e0d8cb40b9884ace14d9b25f686229cb");
        assert_eq!(window.workspace, "4");
        assert_eq!((window.x, window.y, window.width), (1, 0, 2120));
        assert!(window.focused && !window.floating);
    }

    #[test]
    fn only_the_window_with_keyboard_focus_counts_as_focused() {
        let mut window = captured_window();
        window["active"] = json!(false);
        assert!(!window_from(&window, &HashMap::new()).focused);
    }

    #[test]
    fn a_workspace_keeps_its_stable_id() {
        let workspace = workspace_from(&captured_workspaces()[1]);
        assert_eq!(workspace.id, "umbriel:ws-5");
        assert_eq!(workspace.name, "4");
        assert!(workspace.active);
        assert_eq!(workspace.windows, 1);
    }

    #[test]
    fn switching_resolves_the_id_to_its_current_index_and_output() {
        assert_eq!(
            switch_args("ws-5", &captured_workspaces()),
            ["workspace-switch", "--index", "4", "--output", "eDP-1"]
        );
    }

    #[test]
    fn switching_by_name_finds_the_workspace_too() {
        assert_eq!(
            switch_args("1", &captured_workspaces()),
            ["workspace-switch", "--index", "1", "--output", "eDP-1"]
        );
    }

    #[test]
    fn an_unknown_number_switches_by_index_on_the_focused_output() {
        assert_eq!(switch_args("7", &[]), ["workspace-switch", "--index", "7"]);
    }

    #[test]
    fn an_unknown_name_is_passed_through() {
        assert_eq!(switch_args("web", &[]), ["workspace-switch", "web"]);
    }

    #[test]
    fn a_monitor_reports_its_logical_size() {
        let monitor = monitor_from(&captured_output());
        assert_eq!((monitor.width, monitor.height), (2160, 1440));
        assert!(monitor.focused);
    }

    #[test]
    fn a_column_scrolled_off_screen_is_not_a_capture_region() {
        let outputs = [captured_output()];
        let mut window = captured_window();
        assert!(on_its_output(&region_from(&window), &outputs));
        window["x"] = json!(2200);
        assert!(!on_its_output(&region_from(&window), &outputs));
        window["x"] = json!(-2102);
        assert!(on_its_output(&region_from(&window), &outputs));
    }
}
