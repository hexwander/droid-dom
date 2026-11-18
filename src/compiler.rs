use crate::cdp::{CdpDomItem, CdpPageTarget, WebViewSocketEndpoint};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct RawSnapshot {
    pub ok: bool,
    #[serde(default)]
    pub sdk: i32,
    #[serde(default)]
    pub uid: i32,
    #[serde(default, rename = "displayId")]
    pub display_id: i32,
    #[serde(default, rename = "screenState")]
    pub screen_state: String,
    #[serde(default, rename = "screenW")]
    pub screen_w: i32,
    #[serde(default, rename = "screenH")]
    pub screen_h: i32,
    #[serde(default)]
    pub rotation: i32,
    #[serde(default, rename = "hydratedHybrid")]
    pub hydrated_hybrid: i32,
    #[serde(default, rename = "agentLatencyUs")]
    pub agent_latency_us: u64,
    #[serde(default, rename = "rawNodeCount")]
    pub raw_node_count: usize,
    #[serde(default, rename = "webviewEndpoints")]
    pub webview_endpoints: Vec<WebViewSocketEndpoint>,
    #[serde(default)]
    pub windows: Vec<RawWindow>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct RawWindow {
    pub id: i32,
    pub layer: i32,
    #[serde(rename = "type")]
    pub win_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pkg: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub bounds: [i32; 4],
    pub root: Option<RawNode>,
}

#[derive(Debug, Deserialize)]
pub struct RawNode {
    pub n: i32,
    #[serde(default)]
    pub cls: String,
    #[serde(default)]
    pub res: String,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub txt: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub hint: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub supp: String,
    #[serde(default)]
    pub ctitle: String,
    #[serde(default)]
    pub crole: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub virt: bool,
    #[serde(default)]
    pub clk: bool,
    #[serde(default)]
    pub lclk: bool,
    #[serde(default)]
    pub scr: bool,
    #[serde(default)]
    pub edt: bool,
    #[serde(default)]
    pub foc: bool,
    #[serde(default)]
    pub sel: bool,
    #[serde(default, rename = "chkAble")]
    pub chk_able: bool,
    #[serde(default = "default_true")]
    pub ena: bool,
    #[serde(default)]
    pub chk: i32,
    #[serde(default)]
    pub exp: i32,
    #[serde(default)]
    pub req: bool,
    #[serde(default)]
    pub sens: bool,
    #[serde(default)]
    pub pwd: bool,
    #[serde(default)]
    pub b: [i32; 4],
    #[serde(default)]
    pub c: Vec<RawNode>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledElement {
    pub ref_id: usize,
    pub raw_id: i32,
    pub window_type: String,
    pub pkg: String,
    pub role: String,
    pub label: String,
    pub url: String,
    pub resource_id: String,
    pub cdp_socket: Option<String>,
    pub cdp_selector: Option<String>,
    pub flags: Vec<String>,
    pub bounds: [i32; 4],
    pub center: [i32; 2],
    pub depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedSessionState {
    pub serial: String,
    pub display_id: i32,
    pub screen_w: i32,
    pub screen_h: i32,
    pub active_pkg: String,
    pub elements: BTreeMap<usize, CompiledElement>,
    pub compact_lines: Vec<String>,
}

#[allow(dead_code)]
pub struct CompileOutput {
    pub state: PersistedSessionState,
    pub compact_text: String,
    pub estimated_tokens: usize,
    pub culled_occluded_count: usize,
}

pub struct CdpAttachment {
    pub socket: String,
    pub pkg: String,
    pub page: CdpPageTarget,
    pub items: Vec<CdpDomItem>,
}

pub fn compile_semantic_dom(
    serial: &str,
    snap: &RawSnapshot,
    cdp_attachments: &[CdpAttachment],
    include_ime: bool,
) -> CompileOutput {
    let mut elements = BTreeMap::new();
    let mut compact_lines = Vec::new();
    let mut next_ref: usize = 1;
    let mut occluders: Vec<[i32; 4]> = Vec::new();
    let mut culled_occluded_count = 0usize;
    let mut active_pkg = String::new();
    let mut webview_viewport_offset = [0i32, 0i32];

    for win in &snap.windows {
        if win.active && !win.pkg.is_empty() {
            active_pkg = win.pkg.clone();
        }
        if let Some(root) = &win.root
            && let Some(wv_bounds) = find_first_webview_bounds(root)
        {
            webview_viewport_offset = [wv_bounds[0], wv_bounds[1]];
        }
    }
    if active_pkg.is_empty()
        && let Some(first_app) = snap.windows.iter().find(|w| w.win_type == "APP")
    {
        active_pkg = first_app.pkg.clone();
    }

    for win in &snap.windows {
        let w = win.bounds[2] - win.bounds[0];
        let h = win.bounds[3] - win.bounds[1];

        // Collapse soft-keyboard IME keys by default (saves ~150 tokens + prevents clipboard suggestion leaks)
        // while STILL registering the keyboard rect as a Z-order occluder for windows underneath!
        if win.win_type == "IME" && !include_ime {
            compact_lines.push(format!(
                "# Window [IME] pkg={} layer={} (Keyboard Active — use `type <ref> <text>`; pass --include-ime for keys)",
                if win.pkg.is_empty() { "-" } else { &win.pkg },
                win.layer
            ));
            if w > 80 && h > 80 {
                occluders.push(win.bounds);
            }
            continue;
        }

        let Some(root) = &win.root else { continue };

        let mut win_elements = Vec::new();
        walk_and_collapse(
            root,
            &win.win_type,
            &win.pkg,
            snap.screen_w,
            snap.screen_h,
            &occluders,
            0,
            &mut next_ref,
            &mut culled_occluded_count,
            &mut win_elements,
        );

        if !win_elements.is_empty() {
            compact_lines.push(format!(
                "# Window [{}] pkg={} layer={}{}",
                win.win_type,
                if win.pkg.is_empty() { "-" } else { &win.pkg },
                win.layer,
                if win.active { " (ACTIVE)" } else { "" }
            ));
            for el in &win_elements {
                compact_lines.push(format_element_line(el));
                elements.insert(el.ref_id, el.clone());
            }
        }

        let screen_area = (snap.screen_w.max(1) as i64) * (snap.screen_h.max(1) as i64);
        let win_area = (w.max(0) as i64) * (h.max(0) as i64);
        let is_fullscreen_sparse_overlay =
            win_area * 100 >= screen_area * 85 && win_elements.len() <= 2 && !win.active;

        if win.win_type == "IME" && w > 80 && h > 80 {
            occluders.push(win.bounds);
        } else if win.win_type == "APP" && w > 80 && h > 80 {
            if is_fullscreen_sparse_overlay {
                // Transparent floating bubble wrapper: occlude only actual element rects
                for el in &win_elements {
                    occluders.push(el.bounds);
                }
            } else if win.active || win_elements.len() >= 3 {
                occluders.push(win.bounds);
            }
        }
    }

    // Splice live CDP WebView DOM items directly into the unified @ref address space!
    for att in cdp_attachments {
        if att.items.is_empty() {
            continue;
        }
        compact_lines.push(format!(
            "# WebView CDP [socket={} pkg={} url={}]",
            att.socket,
            if att.pkg.is_empty() { "-" } else { &att.pkg },
            att.page.url
        ));

        for item in &att.items {
            let ref_id = next_ref;
            next_ref += 1;

            let mapped_bounds = [
                item.rect[0] + webview_viewport_offset[0],
                item.rect[1] + webview_viewport_offset[1],
                item.rect[2] + webview_viewport_offset[0],
                item.rect[3] + webview_viewport_offset[1],
            ];
            let cx = (mapped_bounds[0] + mapped_bounds[2]) / 2;
            let cy = (mapped_bounds[1] + mapped_bounds[3]) / 2;

            let role = if !item.role.is_empty() {
                item.role.clone()
            } else {
                match item.tag.as_str() {
                    "a" => "link".into(),
                    "button" => "btn".into(),
                    "input" | "textarea" => "input".into(),
                    "select" => "select".into(),
                    _ => item.tag.clone(),
                }
            };

            let mut label_parts = Vec::new();
            if !item.text.is_empty() {
                label_parts.push(item.text.clone());
            }
            if !item.value.is_empty() {
                label_parts.push(format!("val={}", item.value));
            }
            if !item.placeholder.is_empty() {
                label_parts.push(format!("hint={}", item.placeholder));
            }
            let label = label_parts.join(" | ");

            let el = CompiledElement {
                ref_id,
                raw_id: -1,
                window_type: "CDP".into(),
                pkg: att.pkg.clone(),
                role,
                label,
                url: item.href.clone(),
                resource_id: item.selector.clone(),
                cdp_socket: Some(att.socket.clone()),
                cdp_selector: Some(item.selector.clone()),
                flags: vec!["cdp".into(), "click".into()],
                bounds: mapped_bounds,
                center: [cx, cy],
                depth: 1,
            };
            compact_lines.push(format_element_line(&el));
            elements.insert(ref_id, el);
        }
    }

    // Detect OEM custom-kernel browsers (e.g. ColorOS McWebViewCore / UC / Quark) that stub out
    // AccessibilityNodeProvider, and give AI agents an instant actionable hint!
    let has_web_content = elements
        .values()
        .any(|e| e.flags.iter().any(|f| f == "virt" || f == "cdp"));
    if !has_web_content
        && matches!(
            active_pkg.as_str(),
            "com.heytap.browser"
                | "com.nearme.browser"
                | "com.vivo.browser"
                | "com.UCMobile"
                | "com.quark.browser"
                | "com.tencent.mtt"
        )
    {
        compact_lines.push(format!(
            "[Hint: OEM browser `{}` uses a proprietary non-accessible WebView kernel. Re-open the URL with `droiddom open <url>` (auto-selects Chrome/Via/WebView browser for full @ref DOM) or run `droiddom screenshot` for visual read.]",
            active_pkg
        ));
    }

    let wv_summary = if snap.webview_endpoints.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = snap
            .webview_endpoints
            .iter()
            .map(|e| {
                if e.pkg.is_empty() {
                    e.socket.clone()
                } else {
                    format!("{}({})", e.socket, e.pkg)
                }
            })
            .collect();
        format!(" cdp_sockets={}", names.join(","))
    };

    let hydrated_badge = if snap.hydrated_hybrid > 0 {
        format!(" hydrated_hybrid={}", snap.hydrated_hybrid)
    } else {
        String::new()
    };

    let state_label = if snap.screen_state.is_empty() {
        "UNKNOWN"
    } else {
        snap.screen_state.as_str()
    };

    let header = format!(
        "[DroidDOM sdk={} uid={} disp={} state={} screen={}x{} pkg={} raw_nodes={} semantic_refs={} culled={} agent_ms={:.2}{}{}]",
        snap.sdk,
        snap.uid,
        snap.display_id,
        state_label,
        snap.screen_w,
        snap.screen_h,
        if active_pkg.is_empty() {
            "-"
        } else {
            &active_pkg
        },
        snap.raw_node_count,
        elements.len(),
        culled_occluded_count,
        snap.agent_latency_us as f64 / 1000.0,
        hydrated_badge,
        wv_summary
    );

    let mut all_lines = Vec::with_capacity(compact_lines.len() + 2);
    all_lines.push(header);
    if state_label.contains("LOCKED_PIN") {
        all_lines.push(
            "# [ALERT] Device is locked with PIN/Biometrics. Foreground apps are hidden by Android Keyguard; ask the user to unlock.".into(),
        );
    } else if state_label != "AWAKE_UNLOCKED" && state_label != "UNKNOWN" {
        all_lines.push(format!(
            "# [WARN] Screen state is `{}` — background apps may be hidden or frozen! Pass `--wake` (or `droiddom wake`) to auto-wake.",
            state_label
        ));
    }
    all_lines.extend(compact_lines.iter().cloned());

    let compact_text = all_lines.join("\n");
    let estimated_tokens = (compact_text.chars().count() as f64 / 3.2).ceil() as usize;

    CompileOutput {
        state: PersistedSessionState {
            serial: serial.to_string(),
            display_id: snap.display_id,
            screen_w: snap.screen_w,
            screen_h: snap.screen_h,
            active_pkg,
            elements,
            compact_lines,
        },
        compact_text,
        estimated_tokens,
        culled_occluded_count,
    }
}

fn find_first_webview_bounds(node: &RawNode) -> Option<[i32; 4]> {
    if node.cls.contains("WebView") || node.cls.contains("XWalk") {
        return Some(node.b);
    }
    for c in &node.c {
        if let Some(b) = find_first_webview_bounds(c) {
            return Some(b);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn walk_and_collapse(
    node: &RawNode,
    win_type: &str,
    pkg: &str,
    screen_w: i32,
    screen_h: i32,
    occluders: &[[i32; 4]],
    depth: usize,
    next_ref: &mut usize,
    culled_count: &mut usize,
    out: &mut Vec<CompiledElement>,
) {
    let w = node.b[2] - node.b[0];
    let h = node.b[3] - node.b[1];
    if w <= 1 || h <= 1 {
        return;
    }
    if node.b[2] <= 0 || node.b[3] <= 0 || node.b[0] >= screen_w || node.b[1] >= screen_h {
        return;
    }

    let cx = (node.b[0] + node.b[2]) / 2;
    let cy = (node.b[1] + node.b[3]) / 2;

    if occluders
        .iter()
        .any(|occ| cx >= occ[0] && cx <= occ[2] && cy >= occ[1] && cy <= occ[3])
    {
        *culled_count += 1;
        return;
    }

    let is_interactive = node.clk
        || node.lclk
        || node.edt
        || node.scr
        || node.chk_able
        || node.foc
        || !node.url.is_empty();
    let own_text = compose_own_label(node);

    // Aggregate passive sub-labels into a single clickable row/card (Compose / Flutter / Material 3)
    if is_interactive && !node.scr && !has_interactive_descendant(&node.c) && !node.c.is_empty() {
        let mut parts = Vec::new();
        if !own_text.is_empty() {
            parts.push(own_text);
        }
        collect_passive_texts(&node.c, &mut parts);
        parts.dedup();
        let merged_label = parts.join(" · ");

        let ref_id = *next_ref;
        *next_ref += 1;
        out.push(build_element(
            ref_id,
            node,
            win_type,
            pkg,
            merged_label,
            cx,
            cy,
            depth,
        ));
        return;
    }

    let should_emit = is_interactive || !own_text.is_empty() || node.cls.contains("WebView");
    let child_depth = if should_emit { depth + 1 } else { depth };

    if should_emit {
        let ref_id = *next_ref;
        *next_ref += 1;
        out.push(build_element(
            ref_id, node, win_type, pkg, own_text, cx, cy, depth,
        ));
    }

    for child in &node.c {
        walk_and_collapse(
            child,
            win_type,
            pkg,
            screen_w,
            screen_h,
            occluders,
            child_depth,
            next_ref,
            culled_count,
            out,
        );
    }
}

fn has_interactive_descendant(children: &[RawNode]) -> bool {
    for c in children {
        if c.clk || c.lclk || c.edt || c.scr || c.chk_able || !c.url.is_empty() {
            return true;
        }
        if has_interactive_descendant(&c.c) {
            return true;
        }
    }
    false
}

fn collect_passive_texts(children: &[RawNode], acc: &mut Vec<String>) {
    for c in children {
        let t = compose_own_label(c);
        if !t.is_empty() && acc.len() < 6 {
            acc.push(t);
        }
        collect_passive_texts(&c.c, acc);
    }
}

fn compose_own_label(n: &RawNode) -> String {
    let mut parts = Vec::new();
    for s in [&n.txt, &n.desc, &n.state, &n.supp, &n.hint, &n.ctitle] {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !parts.iter().any(|p: &String| p == trimmed) {
            parts.push(trimmed.to_string());
        }
    }
    parts.join(" | ")
}

#[allow(clippy::too_many_arguments)]
fn build_element(
    ref_id: usize,
    n: &RawNode,
    win_type: &str,
    pkg: &str,
    label: String,
    cx: i32,
    cy: i32,
    depth: usize,
) -> CompiledElement {
    let role = infer_role(n);
    let mut flags = Vec::new();
    if n.virt {
        flags.push("virt".into()); // Compose / Flutter / Chromium AXNode
    }
    if n.clk {
        flags.push("click".into());
    }
    if n.lclk {
        flags.push("long".into());
    }
    if n.scr {
        flags.push("scroll".into());
    }
    if n.edt {
        flags.push("edit".into());
    }
    if n.foc {
        flags.push("focused".into());
    }
    if n.sel {
        flags.push("selected".into());
    }
    if !n.ena {
        flags.push("disabled".into());
    }
    if n.chk == 1 {
        flags.push("checked".into());
    } else if n.chk == 2 {
        flags.push("partial".into());
    }
    if n.exp == 1 {
        flags.push("collapsed".into());
    } else if n.exp == 3 {
        flags.push("expanded".into());
    }
    if n.req {
        flags.push("required".into());
    }
    if n.sens {
        flags.push("sensitive".into());
    }
    if n.pwd {
        flags.push("password".into());
    }

    let res = if !n.res.is_empty() {
        n.res.clone()
    } else if !n.uid.is_empty() {
        n.uid.clone()
    } else {
        n.tag.clone()
    };

    CompiledElement {
        ref_id,
        raw_id: n.n,
        window_type: win_type.to_string(),
        pkg: pkg.to_string(),
        role,
        label,
        url: n.url.clone(),
        resource_id: res,
        cdp_socket: None,
        cdp_selector: None,
        flags,
        bounds: n.b,
        center: [cx, cy],
        depth,
    }
}

fn infer_role(n: &RawNode) -> String {
    if !n.crole.is_empty() {
        let cr = n.crole.to_lowercase();
        if cr.contains("link") {
            return "link".into();
        }
        if cr.contains("button") {
            return "btn".into();
        }
        if cr.contains("text") && (n.edt || cr.contains("box") || cr.contains("field")) {
            return "input".into();
        }
        if cr.contains("heading") {
            return "heading".into();
        }
        if cr.contains("check") {
            return "checkbox".into();
        }
        if cr.contains("combo") || cr.contains("popUpButton") {
            return "select".into();
        }
    }
    if !n.url.is_empty() {
        return "link".into();
    }
    let c = n.cls.as_str();
    if n.edt || c.contains("EditText") {
        return "input".into();
    }
    if c.contains("Switch") || (n.chk_able && c.contains("Compound")) {
        return "switch".into();
    }
    if c.contains("CheckBox") {
        return "checkbox".into();
    }
    if c.contains("RadioButton") {
        return "radio".into();
    }
    if c.contains("SeekBar") || c.contains("Slider") {
        return "slider".into();
    }
    if c.contains("WebView") || c.contains("XWalk") {
        return "webview".into();
    }
    if n.scr || c.contains("RecyclerView") || c.contains("ScrollView") || c.contains("ListView") {
        return "list".into();
    }
    if n.clk || c.contains("Button") || c.contains("ImageButton") {
        return "btn".into();
    }
    if c.contains("ImageView") {
        return "img".into();
    }
    "text".into()
}

fn format_element_line(el: &CompiledElement) -> String {
    let indent = "  ".repeat(el.depth.min(6));
    let flag_suffix = if el.flags.is_empty() {
        String::new()
    } else {
        format!(":{}", el.flags.join(","))
    };
    let label_part = if el.label.is_empty() {
        String::new()
    } else {
        let single_line = el
            .label
            .replace(['\r', '\n', '\t'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let truncated: String = single_line.chars().take(90).collect();
        format!(" \"{}\"", truncated.replace('"', "'"))
    };
    let url_part = if el.url.is_empty() {
        String::new()
    } else {
        let short_url: String = el.url.chars().take(70).collect();
        format!(" -> {}", short_url)
    };
    let id_part = if el.resource_id.is_empty() {
        String::new()
    } else {
        let short_id: String = el.resource_id.chars().take(48).collect();
        format!(" #{}", short_id)
    };
    format!(
        "{}@{} [{}{}]{}{}{} ({},{})",
        indent,
        el.ref_id,
        el.role,
        flag_suffix,
        label_part,
        url_part,
        id_part,
        el.center[0],
        el.center[1]
    )
}

pub fn compute_diff(prev: &[String], curr: &[String]) -> String {
    let norm = |s: &str| -> String {
        let trimmed = s.trim_start();
        if let Some(rest) = trimmed.strip_prefix('@')
            && let Some(space_idx) = rest.find(' ')
        {
            return rest[space_idx + 1..].to_string();
        }
        trimmed.to_string()
    };

    let prev_norms: Vec<String> = prev.iter().map(|s| norm(s)).collect();
    let curr_norms: Vec<String> = curr.iter().map(|s| norm(s)).collect();

    let mut out = Vec::new();
    let mut shifted_count = 0usize;
    for (idx, c_raw) in curr.iter().enumerate() {
        if !prev_norms.contains(&curr_norms[idx]) {
            out.push(format!("+ {}", c_raw));
        } else if !prev.iter().any(|p_raw| p_raw == c_raw) {
            shifted_count += 1;
        }
    }
    let removed_count = prev_norms
        .iter()
        .filter(|p| !curr_norms.contains(p))
        .count();
    if out.is_empty() && removed_count == 0 && shifted_count == 0 {
        return "[Diff: No UI semantic changes]".into();
    }
    out.insert(
        0,
        format!(
            "[Diff: +{} added/updated lines, -{} removed lines]",
            out.len(),
            removed_count
        ),
    );
    if shifted_count > 0 {
        out.push(format!(
            "[Note: {} unchanged @ref IDs shifted due to UI insertion/removal — run full `snapshot` before clicking older @refs]",
            shifted_count
        ));
    }
    out.join("\n")
}
