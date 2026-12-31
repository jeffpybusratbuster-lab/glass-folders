// Кратко: родные значки рабочего стола Windows. Папки, у которых есть плитка, на время работы
// программы получают атрибут «скрытый» (их значки пропадают со стола; ярлыки, выделение рамкой,
// меню — как обычно). При выходе атрибут снимается, значки встают на прежние места.
//
// v0.5: no more hiding the whole icon layer (lost selection + loose shortcuts).
// Tried: moving folder icons off-screen (SelectAndPositionItems / LVM_SETITEMPOSITION) -> Explorer
// clamps them into the visible area. So: FILE_ATTRIBUTE_HIDDEN (Explorer hides them, "show hidden
// files" is off by default). Home spots saved in settings -> a killed run is repaired on next start.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::core::{w, Interface, HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows::Win32::System::Memory::{VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE};
use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, IServiceProvider, CLSCTX_ALL};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::{CreateFontIndirectW, DeleteObject, GetDC, GetTextMetricsW, ReleaseDC, SelectObject, LOGFONTW, TEXTMETRICW};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};

const HIDDEN: u32 = 0x2; // FILE_ATTRIBUTE_HIDDEN
const SYSTEM: u32 = 0x4; // FILE_ATTRIBUTE_SYSTEM: Hidden+System = "super-hidden", Explorer keeps
                          // it hidden even with "show hidden files" on (only "show protected
                          // operating system files" reveals it)

/// Whether a Win32 window class name belongs to the Windows desktop shell host.
pub fn is_desktop_class(class: &str) -> bool {
    matches!(class, "Progman" | "WorkerW")
}

/// Top-level desktop host window (Progman or WorkerW) and its direct SHELLDLL_DefView child.
fn desktop_host_and_view() -> Option<(HWND, HWND)> {
    unsafe {
        if let Ok(p) = FindWindowW(w!("Progman"), None) {
            if let Ok(d) = FindWindowExW(Some(p), None, w!("SHELLDLL_DefView"), None) {
                if !d.is_invalid() {
                    return Some((p, d));
                }
            }
        }
        // DefView moved into a WorkerW (wallpaper slideshow, Win+Tab once used, ...)
        let mut found: Option<(HWND, HWND)> = None;
        unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
            unsafe {
                if let Ok(d) = FindWindowExW(Some(h), None, w!("SHELLDLL_DefView"), None) {
                    if !d.is_invalid() {
                        let mut buf = [0u16; 32];
                        let n = GetClassNameW(h, &mut buf) as usize;
                        let class = String::from_utf16_lossy(&buf[..n]);
                        if is_desktop_class(&class) {
                            *(lp.0 as *mut Option<(HWND, HWND)>) = Some((h, d));
                            return false.into();
                        }
                    }
                }
            }
            true.into()
        }
        let _ = EnumWindows(Some(each), LPARAM(&mut found as *mut _ as isize));
        found
    }
}

/// Desktop host window (Progman or WorkerW) directly containing SHELLDLL_DefView.
pub fn desktop_host() -> Option<HWND> {
    desktop_host_and_view().map(|(host, _)| host)
}

/// Desktop icon list view: Progman or a WorkerW -> SHELLDLL_DefView -> SysListView32.
fn icon_view() -> Option<HWND> {
    let (_, def) = desktop_host_and_view()?;
    unsafe { FindWindowExW(Some(def), None, w!("SysListView32"), None).ok() }
}

const ADVANCED: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced");

/// One DWORD under Explorer\Advanced. None = value absent / unreadable.
fn advanced_dword(name: windows::core::PCWSTR) -> Option<u32> {
    let mut v: u32 = 0;
    let mut sz = 4u32;
    let ok = unsafe {
        windows::Win32::System::Registry::RegGetValueW(
            windows::Win32::System::Registry::HKEY_CURRENT_USER,
            ADVANCED,
            name,
            windows::Win32::System::Registry::RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut _ as _),
            Some(&mut sz),
        )
    };
    ok.is_ok().then_some(v)
}

fn set_advanced_dword(name: windows::core::PCWSTR, v: Option<u32>) -> bool {
    use windows::Win32::System::Registry::*;
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, ADVANCED, Some(0), KEY_SET_VALUE, &mut key).is_err() {
            return false;
        }
        let ok = match v {
            Some(v) => RegSetValueExW(key, name, Some(0), REG_DWORD, Some(&v.to_ne_bytes())).is_ok(),
            None => RegDeleteValueW(key, name).is_ok(),
        };
        let _ = RegCloseKey(key);
        if ok {
            // Explorer re-reads its Advanced settings and refreshes the desktop
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
        ok
    }
}

/// User setting "Show desktop icons" (Explorer\Advanced\HideIcons = 1 means off).
fn user_hides_icons() -> bool {
    advanced_dword(w!("HideIcons")).unwrap_or(0) != 0
}

/// "Show protected operating system files" on -> even Hidden+System folder icons show
/// (faded) next to their tiles. Turn it off while the app hides folder icons.
/// Returns the restore token to save (old value, -1 = was absent), None = already off.
pub fn suppress_super_hidden() -> Option<i64> {
    match advanced_dword(w!("ShowSuperHidden")) {
        Some(0) => None,
        old => set_advanced_dword(w!("ShowSuperHidden"), Some(0)).then(|| old.map_or(-1, i64::from)),
    }
}

/// Put ShowSuperHidden back the way the user had it (token from suppress_super_hidden).
pub fn restore_super_hidden(token: Option<i64>) {
    if let Some(t) = token {
        set_advanced_dword(w!("ShowSuperHidden"), (t >= 0).then_some(t as u32));
    }
}

/// v0.4 hid the whole icon layer. Left hidden by a killed v0.4 run (user setting says "show") -> show it.
pub fn unhide_icon_layer() {
    if let Some(lv) = icon_view() {
        unsafe {
            if !IsWindowVisible(lv).as_bool() && !user_hides_icons() {
                let _ = ShowWindow(lv, SW_SHOW);
            }
        }
    }
}

/// Run `f` for every item of the desktop shell view: (view, child pidl, full path, list view origin).
/// False = no desktop view (Explorer still starting, or restarting).
fn each_item(mut f: impl FnMut(&IFolderView, *mut ITEMIDLIST, PathBuf, POINT)) -> bool {
    unsafe {
        (|| -> windows::core::Result<()> {
            let sw: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
            let mut loc = VARIANT::default();
            (*loc.Anonymous.Anonymous).vt = VT_I4;
            (*loc.Anonymous.Anonymous).Anonymous.lVal = 0; // CSIDL_DESKTOP
            let empty = VARIANT::default();
            let mut hwnd = 0i32;
            let disp = sw.FindWindowSW(&loc, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
            let sp: IServiceProvider = disp.cast()?;
            let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser)?;
            let view: IFolderView = browser.QueryActiveShellView()?.cast()?;
            let folder: IShellFolder = view.GetFolder()?;
            let items: IEnumIDList = view.Items(SVGIO_ALLVIEW)?;
            // item positions are list view client coords; list view origin = its screen corner
            let mut origin = POINT::default();
            if let Some(lv) = icon_view() {
                let _ = windows::Win32::Graphics::Gdi::ClientToScreen(lv, &mut origin);
            }
            loop {
                let mut one: [*mut ITEMIDLIST; 1] = [std::ptr::null_mut()];
                let mut got = 0u32;
                if items.Next(&mut one, Some(&mut got)).is_err() || got == 0 {
                    break;
                }
                let pidl = one[0];
                let mut sr = Common::STRRET::default();
                if folder.GetDisplayNameOf(pidl, SHGDN_FORPARSING, &mut sr).is_ok() {
                    let mut s = PWSTR::null();
                    if StrRetToStrW(&mut sr, Some(pidl), &mut s).is_ok() {
                        let path = PathBuf::from(s.to_string().unwrap_or_default());
                        CoTaskMemFree(Some(s.0 as _));
                        f(&view, pidl, path, origin);
                    }
                }
                CoTaskMemFree(Some(pidl as _));
            }
            Ok(())
        })()
        .is_ok()
    }
}

/// Screen position (physical px, top-left of icon) of every desktop item, by full path.
/// None = Explorer has no desktop view yet.
pub fn icon_positions() -> Option<HashMap<PathBuf, POINT>> {
    let mut out = HashMap::new();
    let listed = each_item(|view, pidl, path, o| {
        if let Ok(p) = unsafe { view.GetItemPosition(pidl) } {
            out.insert(path, POINT { x: p.x + o.x, y: p.y + o.y });
        }
    });
    listed.then_some(out)
}

thread_local! {
    /// Last measured (spacing, dpi, offset) of the drawn icon graphic inside its
    /// desktop item; see icon_visual_offset. Cached: measuring allocates in Explorer.
    static VISUAL_OFFSET: RefCell<Option<(POINT, u32, (i32, i32))>> = const { RefCell::new(None) };
}

/// Most common (dx, dy) pair; ties go to the pair closest to (0, 0).
fn modal_pair(pairs: &[(i32, i32)]) -> Option<(i32, i32)> {
    let mut best: Option<((i32, i32), usize)> = None;
    for &p in pairs {
        let n = pairs.iter().filter(|&&q| q == p).count();
        let better = match best {
            None => true,
            Some((bp, bn)) => n > bn || (n == bn && p.0.abs() + p.1.abs() < bp.0.abs() + bp.1.abs()),
        };
        if better {
            best = Some((p, n));
        }
    }
    best.map(|(p, _)| p)
}

/// How far the *drawn* icon graphic sits from the item position Explorer reports
/// (GetItemPosition / LVM_GETITEMPOSITION), measured on the live desktop list view:
/// LVM_GETITEMRECT with LVIR_ICON gives the graphic's own rect, and its top is a few
/// px BELOW the item position (the item box starts above the picture). Snapping a
/// tile's glass to the item position therefore leaves it visibly higher than the
/// neighbouring app icons even when the lattice arithmetic is exact. The rect lives
/// in Explorer's process, so it is read through a small remote allocation (the
/// standard way to query the desktop list view). Modal value over the first items,
/// cached per spacing+DPI. None = could not measure (Explorer busy/starting).
fn measure_icon_visual_offset() -> Option<(i32, i32)> {
    const LVM_GETITEMCOUNT: u32 = 0x1000 + 4;
    const LVM_GETITEMRECT: u32 = 0x1000 + 14;
    const LVM_GETITEMPOSITION: u32 = 0x1000 + 16;
    const LVIR_ICON: i32 = 1;
    let lv = icon_view()?;
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(lv, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let proc = OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE, false, pid).ok()?;
        let remote = VirtualAllocEx(proc, None, 64, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        let mut pairs: Vec<(i32, i32)> = Vec::new();
        if !remote.is_null() {
            let mut r = 0usize;
            let ok = SendMessageTimeoutW(lv, LVM_GETITEMCOUNT, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 500, Some(&mut r));
            let count = if ok.0 != 0 { (r as i32).clamp(0, 256) } else { 0 };
            for i in 0..count.min(64) {
                // graphic rect (LVIR_ICON) at remote+16, item position at remote+0
                let want = RECT { left: LVIR_ICON, top: 0, right: 0, bottom: 0 };
                if WriteProcessMemory(proc, remote.add(16), &want as *const _ as *const _, std::mem::size_of::<RECT>(), None).is_err() {
                    break;
                }
                let mut rr = 0usize;
                let ok = SendMessageTimeoutW(lv, LVM_GETITEMRECT, WPARAM(i as usize), LPARAM(remote.add(16) as isize), SMTO_ABORTIFHUNG, 500, Some(&mut rr));
                if ok.0 == 0 || rr == 0 {
                    continue;
                }
                let mut rect = RECT::default();
                if ReadProcessMemory(proc, remote.add(16), &mut rect as *mut _ as *mut _, std::mem::size_of::<RECT>(), None).is_err() {
                    break;
                }
                let zero = POINT::default();
                if WriteProcessMemory(proc, remote, &zero as *const _ as *const _, std::mem::size_of::<POINT>(), None).is_err() {
                    break;
                }
                let mut pr = 0usize;
                let ok = SendMessageTimeoutW(lv, LVM_GETITEMPOSITION, WPARAM(i as usize), LPARAM(remote as isize), SMTO_ABORTIFHUNG, 500, Some(&mut pr));
                if ok.0 == 0 {
                    continue;
                }
                let mut pos = POINT::default();
                if ReadProcessMemory(proc, remote, &mut pos as *mut _ as *mut _, std::mem::size_of::<POINT>(), None).is_err() {
                    break;
                }
                let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
                let (dx, dy) = (rect.left - pos.x, rect.top - pos.y);
                if (8..=512).contains(&w) && (8..=512).contains(&h) && (-64..=64).contains(&dx) && (-16..=64).contains(&dy) {
                    pairs.push((dx, dy));
                }
            }
            let _ = VirtualFreeEx(proc, remote, 0, MEM_RELEASE);
        }
        let _ = CloseHandle(proc);
        modal_pair(&pairs)
    }
}

/// Drawn-icon offset from the reported item position (physical px), auto-measured
/// from Explorer (see measure_icon_visual_offset); (0, 0) until a measurement lands.
pub fn icon_visual_offset(spacing: POINT) -> (i32, i32) {
    let dpi = desktop_dpi();
    if let Some((sp, d, off)) = VISUAL_OFFSET.with(|c| *c.borrow()) {
        if sp == spacing && d == dpi {
            return off;
        }
    }
    match measure_icon_visual_offset() {
        Some(off) => {
            let old = VISUAL_OFFSET.with(|c| c.borrow().map(|(_, _, o)| o));
            if old != Some(off) {
                diag(&format!("icon visual offset dx={} dy={} (LVIR_ICON vs item position, spacing=({},{}) dpi={dpi})", off.0, off.1, spacing.x, spacing.y));
            }
            VISUAL_OFFSET.with(|c| *c.borrow_mut() = Some((spacing, dpi, off)));
            off
        }
        None => VISUAL_OFFSET.with(|c| c.borrow().map(|(_, _, o)| o)).unwrap_or((0, 0)),
    }
}

/// Last measured drawn-icon offset, without measuring again (for diag lines).
pub fn last_icon_visual_offset() -> (i32, i32) {
    VISUAL_OFFSET.with(|c| c.borrow().map(|(_, _, o)| o)).unwrap_or((0, 0))
}

/// Desktop icon grid: (cell spacing, icon origin) in physical px, from Explorer itself
/// (IFolderView::GetSpacing + the spots icons actually stand on). The origin is the
/// residue of the icon item's top-left corner (GetItemPosition) lowered by the drawn
/// graphic's measured offset inside the item, so it is where the neighbouring app
/// icon's *picture* starts, NOT the cell corner: the cell starts half the spare
/// width further left and at the item top. None = no desktop view.
pub fn desktop_grid() -> Option<(POINT, POINT)> {
    let mut spacing = POINT::default();
    let mut spots: Vec<POINT> = Vec::new();
    let listed = each_item(|view, pidl, _path, o| {
        if spacing.x == 0 {
            let mut pt = POINT::default();
            if unsafe { view.GetSpacing(&mut pt) }.is_ok() {
                spacing = pt;
            }
        }
        if let Ok(p) = unsafe { view.GetItemPosition(pidl) } {
            spots.push(POINT { x: p.x + o.x, y: p.y + o.y });
        }
    });
    if !listed || spacing.x <= 0 || spacing.y <= 0 {
        return None;
    }
    // grid origin = the residue (mod spacing) most icons share, per axis
    let residue = |vals: &[i32], pitch: i32| -> i32 {
        let mut best = (0i32, 0usize);
        for v in vals {
            let r = v.rem_euclid(pitch);
            let n = vals.iter().filter(|x| x.rem_euclid(pitch) == r).count();
            if n > best.1 {
                best = (r, n);
            }
        }
        best.0
    };
    let xs: Vec<i32> = spots.iter().map(|p| p.x).collect();
    let ys: Vec<i32> = spots.iter().map(|p| p.y).collect();
    // item x already is the graphic's left edge; item y is the item box top, a few
    // px above the drawn picture -> lower the origin by the measured graphic offset
    let (_dx, dy) = icon_visual_offset(spacing);
    Some((spacing, POINT { x: residue(&xs, spacing.x), y: residue(&ys, spacing.y) + dy }))
}

/// Desktop icon metrics in physical px, all read from the system (no guessed ratios):
/// icon graphic size from Explorer (IFolderView2, nominal/logical px -> scaled by the
/// desktop window's DPI), icon-title font from SPI_GETICONTITLELOGFONT (already scaled
/// to the system DPI -> rescaled to the desktop DPI), label line height measured with
/// GDI text metrics on that exact font. A 1x1 tile's glass box and name label then
/// match the neighbouring desktop icons exactly.
#[derive(Clone, Debug, PartialEq)]
pub struct DeskMetrics {
    pub icon: i32,       // icon graphic size, physical px
    pub font: i32,       // icon-title font size, physical px
    pub weight: i32,
    pub family: String,  // icon-title font face
    pub line: i32,       // label line height (GDI tmHeight + external leading), physical px
    pub dpi: u32,        // desktop window DPI the physical px above are for
    pub raw_icon: i32,   // IFolderView2 nominal icon size before DPI scaling (diag)
}

/// Label strip geometry (physical px): (gap under glass, text box height, strip height).
/// The text box holds two full label lines plus slack for the renderer's own line
/// spacing, so a wrapped two-line name ("New folder") is never clipped or elided.
pub fn label_strip(font: i32, line: i32) -> (i32, i32, i32) {
    let gap = (font / 6).max(2);
    let text_h = 2 * line + (font * 2 / 5).max(4);
    (gap, text_h, gap + text_h + 4) // +4: shadow offset + breathing room at the bottom
}

fn desktop_dpi() -> u32 {
    let dpi = desktop_host().map(|h| unsafe { GetDpiForWindow(h) }).unwrap_or(0);
    if dpi > 0 { dpi } else { unsafe { GetDpiForSystem() } }
}

/// Metrics from the system. None = Explorer has no desktop view yet (icon size unknown);
/// the caller keeps its previous/fallback metrics instead of inventing new ones.
pub fn desktop_metrics() -> Option<DeskMetrics> {
    let mut raw_icon = 0i32;
    each_item(|view, _pidl, _path, _o| {
        if raw_icon == 0 {
            if let Ok(v2) = view.cast::<IFolderView2>() {
                let mut mode = FOLDERVIEWMODE::default();
                let mut size = 0i32;
                if unsafe { v2.GetViewModeAndIconSize(&mut mode, &mut size) }.is_ok() {
                    raw_icon = size;
                }
            }
        }
    });
    if raw_icon <= 0 {
        return None;
    }
    let mut lf = LOGFONTW::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETICONTITLELOGFONT,
            std::mem::size_of::<LOGFONTW>() as u32,
            Some(&mut lf as *mut _ as *mut std::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    let dpi = desktop_dpi();
    let sys_dpi = unsafe { GetDpiForSystem() }.max(1);
    // nominal icon size (48 = medium) is in 96-dpi logical px; the desktop renders it
    // scaled by the desktop DPI (48 -> 72 at 144 dpi)
    let icon = (raw_icon as f32 * dpi as f32 / 96.0).round() as i32;
    // LOGFONT height is already in system-DPI px; rescale to the desktop DPI
    let raw_font = if ok { lf.lfHeight.abs() } else { 0 };
    let font = if raw_font > 0 {
        (raw_font as f32 * dpi as f32 / sys_dpi as f32).round() as i32
    } else {
        (12.0 * dpi as f32 / 96.0).round() as i32 // 9pt icon title at 96 dpi
    };
    let weight = if ok && lf.lfWeight > 0 { lf.lfWeight } else { 400 };
    let family = {
        let end = lf.lfFaceName.iter().position(|&c| c == 0).unwrap_or(lf.lfFaceName.len());
        let name = String::from_utf16_lossy(&lf.lfFaceName[..end]);
        if name.trim().is_empty() { "Segoe UI".to_string() } else { name }
    };
    // real line height of that font, measured by GDI (tmHeight + external leading),
    // rescaled from system DPI to desktop DPI like the font size
    let line = unsafe {
        let mut measured = 0i32;
        if ok {
            let hfont = CreateFontIndirectW(&lf);
            if !hfont.is_invalid() {
                let dc = GetDC(None);
                if !dc.is_invalid() {
                    let old = SelectObject(dc, hfont.into());
                    let mut tm = TEXTMETRICW::default();
                    if GetTextMetricsW(dc, &mut tm).as_bool() {
                        measured = tm.tmHeight + tm.tmExternalLeading;
                    }
                    SelectObject(dc, old);
                    ReleaseDC(None, dc);
                }
                let _ = DeleteObject(hfont.into());
            }
        }
        if measured > 0 {
            (measured as f32 * dpi as f32 / sys_dpi as f32).round() as i32
        } else {
            font * 4 / 3
        }
    };
    Some(DeskMetrics { icon, font, weight, family, line: line.max(font), dpi, raw_icon })
}

/// Fallback before Explorer's desktop view exists: medium icons + the system icon-title
/// font size at the system DPI. Replaced by desktop_metrics() as soon as Explorer answers.
pub fn fallback_metrics() -> DeskMetrics {
    let dpi = desktop_dpi();
    let font = (12.0 * dpi as f32 / 96.0).round() as i32;
    DeskMetrics {
        icon: (48.0 * dpi as f32 / 96.0).round() as i32,
        font,
        weight: 400,
        family: "Segoe UI".to_string(),
        line: font * 4 / 3,
        dpi,
        raw_icon: 48,
    }
}

/// Move desktop icons to screen points. Returns how many were found and moved.
fn place(to: &HashMap<PathBuf, POINT>) -> usize {
    let mut n = 0;
    each_item(|view, pidl, path, o| {
        if let Some(p) = to.get(&path) {
            let pt = [POINT { x: p.x - o.x, y: p.y - o.y }];
            let ids = [pidl as *const ITEMIDLIST];
            if unsafe { view.SelectAndPositionItems(1, ids.as_ptr(), Some(pt.as_ptr()), SVSI_POSITIONITEM.0 as u32) }.is_ok() {
                n += 1;
            }
        }
    });
    n
}


/// Put one desktop icon at screen point `at` (its top-left). False = Explorer does not list it (yet).
pub fn place_icon(path: &Path, at: POINT) -> bool {
    place(&HashMap::from([(path.to_path_buf(), at)])) == 1
}

thread_local! {
    /// Folders we hid -> home spots of their icons (screen px).
    static HOME: RefCell<HashMap<PathBuf, POINT>> = RefCell::new(HashMap::new());
}

/// Diagnostic line to %APPDATA%\glass-folders\diag.log (grid/DPI/hide evidence from the
/// real desktop; the tile layer itself cannot be screenshot from outside).
pub fn diag(msg: &str) {
    if let Some(app) = std::env::var_os("APPDATA") {
        let dir = PathBuf::from(app).join("glass-folders");
        let _ = std::fs::create_dir_all(&dir);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("diag.log")) {
            let _ = writeln!(f, "{msg}");
        }
    }
}

/// Known-folder Desktop + Public Desktop paths (OneDrive redirect check for diag).
fn known_desktops() -> String {
    let mut out = Vec::new();
    for (name, id) in [("Desktop", &FOLDERID_Desktop), ("PublicDesktop", &FOLDERID_PublicDesktop)] {
        let p = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }
            .map(|s| unsafe { s.to_string().unwrap_or_default() })
            .unwrap_or_else(|_| "?".into());
        out.push(format!("{name}={p}"));
    }
    out.join(" ")
}

/// Tell Explorer an item changed AND its parent dir changed, flushed: SHCNE_ATTRIBUTES
/// alone often leaves the already-rendered desktop SysListView32 item in place (faded
/// duplicate next to the tile); UPDATEDIR forces the desktop view to re-enumerate.
fn notify_item(dir: &Path) {
    let path = HSTRING::from(dir.as_os_str());
    unsafe {
        SHChangeNotify(SHCNE_ATTRIBUTES, SHCNF_PATHW | SHCNF_FLUSH, Some(path.as_ptr() as _), None);
        SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW | SHCNF_FLUSH, Some(path.as_ptr() as _), None);
        if let Some(parent) = dir.parent() {
            let pp = HSTRING::from(parent.as_os_str());
            SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_PATHW | SHCNF_FLUSH, Some(pp.as_ptr() as _), None);
        }
    }
}

/// Set / clear the hidden attribute; tell Explorer at once. Returns true if it changed.
/// Notifies even when the attribute is already right: a previous run may have set it
/// while this Explorer session still renders the stale desktop item.
fn set_hidden(dir: &Path, on: bool) -> bool {
    let Ok(m) = std::fs::metadata(dir) else { return false };
    let a = m.file_attributes();
    let n = if on { a | HIDDEN | SYSTEM } else { a & !(HIDDEN | SYSTEM) };
    let mut changed = false;
    if n != a {
        let path = HSTRING::from(dir.as_os_str());
        unsafe {
            if SetFileAttributesW(&path, FILE_FLAGS_AND_ATTRIBUTES(n)).is_err() {
                diag(&format!("set_hidden {} on={on} attrs {a:#x}->{n:#x} FAILED {}", dir.display(), known_desktops()));
                return false;
            }
        }
        changed = true;
    }
    notify_item(dir);
    let after = std::fs::metadata(dir).map(|m| m.file_attributes()).unwrap_or(0);
    diag(&format!("set_hidden {} on={on} attrs {a:#x}->{after:#x} changed={changed} {}", dir.display(), known_desktops()));
    changed
}

/// Folder icon off the desktop (it has a tile now). `home` = where its icon stood, kept for restore.
pub fn hide_folder(dir: &Path, home: POINT) {
    set_hidden(dir, true);
    HOME.with(|h| h.borrow_mut().insert(dir.to_path_buf(), home));
}

/// Folder renamed by us: its saved icon spot follows the new path.
pub fn rename_folder(old: &Path, new: &Path) {
    HOME.with(|h| {
        let mut h = h.borrow_mut();
        if let Some(home) = h.remove(old) {
            h.insert(new.to_path_buf(), home);
        }
    });
}

/// Folder no longer ours (tile gone, folder deleted / moved away): visible again if it still exists.
pub fn forget_folder(dir: &Path) {
    let was = HOME.with(|h| h.borrow_mut().remove(dir));
    if was.is_some() && dir.exists() {
        set_hidden(dir, false);
    }
}

/// User is typing a name on the desktop (Explorer's in-place rename box is open), e.g. "New folder".
pub fn renaming() -> bool {
    const LVM_GETEDITCONTROL: u32 = 0x1000 + 24;
    let Some(lv) = icon_view() else { return false };
    let mut r = 0usize;
    unsafe {
        let ok = SendMessageTimeoutW(lv, LVM_GETEDITCONTROL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 200, Some(&mut r));
        ok.0 != 0 && r != 0
    }
}

/// Folders visible again, icons back on their spots. Safe to call many times.
/// `extra`: spots saved by a killed run. Waits (max ~2 s) for Explorer to show the icons, then places them.
pub fn restore_folders(extra: &HashMap<PathBuf, POINT>) {
    let mut home = HOME.with(|h| std::mem::take(&mut *h.borrow_mut()));
    home.extend(extra.iter().map(|(k, v)| (k.clone(), *v)));
    home.retain(|d, _| d.exists());
    if home.is_empty() {
        return;
    }
    for d in home.keys() {
        set_hidden(d, false);
    }
    // Explorer adds them back asynchronously, at some free spot -> put each where it was
    for _ in 0..20 {
        if place(&home) == home.len() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod label_tests {
    use super::{label_strip, modal_pair};
    // catches: one odd desktop item (renaming, half-off-screen) skewing the measured
    // drawn-icon offset that lowers every tile
    #[test]
    fn visual_offset_is_modal() {
        assert_eq!(modal_pair(&[(0, 5), (0, 5), (0, 5), (2, 9)]), Some((0, 5)));
        assert_eq!(modal_pair(&[(0, 5), (0, 3)]), Some((0, 3))); // tie -> closest to zero
        assert_eq!(modal_pair(&[]), None);
    }
    // catches: label strip sized in logical px shrinking with tile zoom, clipping
    // the second line of a wrapped name ("New folder" -> "New folde...")
    #[test]
    fn strip_holds_two_label_lines() {
        let (gap, text_h, strip) = label_strip(18, 24); // 144-dpi desktop label font
        assert!(text_h >= 2 * 24, "text box {text_h} < two lines");
        assert_eq!(strip, gap + text_h + 4);
        let (_, text_h, _) = label_strip(12, 16); // 96 dpi
        assert!(text_h >= 2 * 16);
    }
}
