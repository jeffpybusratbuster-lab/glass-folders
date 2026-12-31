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
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, IServiceProvider, CLSCTX_ALL};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::LOGFONTW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;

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

/// Desktop icon grid: (cell spacing, grid origin) in physical px, from Explorer itself
/// (IFolderView::GetSpacing + the spots icons actually stand on), so a tile can land
/// exactly in line with the neighbouring app icons. None = no desktop view yet.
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
    diag(&format!("grid spacing=({},{}) spots={:?}", spacing.x, spacing.y, spots.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>()));
    let xs: Vec<i32> = spots.iter().map(|p| p.x).collect();
    let ys: Vec<i32> = spots.iter().map(|p| p.y).collect();
    Some((spacing, POINT { x: residue(&xs, spacing.x), y: residue(&ys, spacing.y) }))
}

/// Desktop icon metrics in physical px: icon graphic size + icon-title font size/weight,
/// read from Explorer (IFolderView2) and the system icon-title LOGFONT, so a 1x1 tile's
/// glass box and name label match the neighbouring desktop icons exactly.
pub fn desktop_metrics() -> (i32, i32, i32) {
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
    let raw_font = if ok { lf.lfHeight.abs() } else { 0 };
    let weight = if ok && lf.lfWeight > 0 { lf.lfWeight } else { 400 };
    let dpi = unsafe { GetDpiForSystem() } as f32;
    // Explorer/LOGFONT may report logical (96dpi) or physical px depending on awareness;
    // pick the candidate consistent with the physical grid spacing (112px cell here:
    // icon ~0.64x spacing, title font ~0.16x spacing).
    let sp = desktop_grid().map(|(s, _)| s.x).unwrap_or(112) as f32;
    let pick = |raw: i32, want: f32, fallback: i32| -> i32 {
        if raw <= 0 { return fallback; }
        let a = raw as f32;
        let b = raw as f32 * dpi / 96.0;
        if (b - want).abs() < (a - want).abs() { b.round() as i32 } else { raw }
    };
    let icon = pick(raw_icon, sp * 0.64, 72);
    let font = pick(raw_font, sp * 0.16, 18);
    diag(&format!("metrics raw_icon={raw_icon} raw_font={raw_font} dpi={dpi} icon={icon} font={font} weight={weight}"));
    (icon, font, weight)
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
