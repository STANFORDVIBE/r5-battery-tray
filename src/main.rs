// Иконка в трее с зарядом Attack Shark R5 Ultra (VID 373E, PID 0046 провод / 0047 донгл).
// Протокол: feature-report 65 байт, запрос 00 00 00 02 02 00 83, ответ: [1]=A1, [7]=зарядка, [8]=процент.
// Чистый Win32 без рантаймов: скрытое окно + Shell_NotifyIcon, опрос раз в 30 с.
#![windows_subsystem = "windows"]

mod mouse;
mod panel;

use std::{cell::RefCell, mem, ptr, thread};
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::*,
    Devices::HumanInterfaceDevice::*,
    Foundation::*,
    Graphics::Gdi::*,
    System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW},
    System::Registry::*,
    System::Threading::{CreateMutexW, CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE},
    Networking::WinInet::DeleteUrlCacheEntryW,
    Security::Cryptography::*,
    System::Com::Urlmon::URLDownloadToFileW,
    UI::Shell::*,
    UI::WindowsAndMessaging::*,
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_BATTERY: u32 = WM_APP + 2; // заряд прочитан в фоне: wparam = процент | зарядка << 8 | ответила << 9
const ID_REFRESH: usize = 1;
const ID_AUTORUN: usize = 2;
const ID_EXIT: usize = 3;
const ID_UPDATE: usize = 4;
const ID_RESET: usize = 5;
const REPO: &str = "STANFORDVIBE/r5-battery-tray";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const APP: &str = "R5BatteryTray";

struct State {
    hwnd: HWND,
    icon: HICON,
    tip: String,
    last_tip: Option<String>, // последний удачный ответ: спящая мышь заряд не отдаёт, держим старый
    taskbar_msg: u32,
    mutex: HANDLE, // отпускаем перед перезапуском после обновления, иначе новая копия решит, что уже запущена
}

thread_local! {
    static ST: RefCell<State> = const { RefCell::new(State {
        hwnd: ptr::null_mut(), icon: ptr::null_mut(), tip: String::new(),
        last_tip: None, taskbar_msg: 0, mutex: ptr::null_mut(),
    }) };
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const SINGLE: &str = "R5BatteryTray_single";
const READY: &str = "R5BatteryTray_UPDATE_READY";

fn main() {
    unsafe {
        let mutex = CreateMutexW(ptr::null(), 1, w(SINGLE).as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
        let hinst = GetModuleHandleW(ptr::null());
        let cls = w(APP);
        let mut wc: WNDCLASSW = mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = cls.as_ptr();
        RegisterClassW(&wc);
        // обычное (не message-only) скрытое окно: иначе не придёт TaskbarCreated после перезапуска проводника
        let hwnd = CreateWindowExW(0, cls.as_ptr(), cls.as_ptr(), 0, 0, 0, 0, 0,
            ptr::null_mut(), ptr::null_mut(), hinst, ptr::null());
        let tb = RegisterWindowMessageW(w("TaskbarCreated").as_ptr());
        ST.with(|s| { let mut s = s.borrow_mut(); s.hwnd = hwnd; s.taskbar_msg = tb; s.mutex = mutex; });
        if hwnd.is_null() { return; }
        autorun_fix_path();
        SetProcessDPIAware();
        panel::init();

        ST.with(|s| {
            let mut s = s.borrow_mut();
            set_icon(&mut s, make_icon(0, false));
            s.tip = "R5 Ultra: ищу мышь…".into();
        });
        notify(NIM_ADD);
        if let Ok(name) = std::env::var(READY) {
            let event = OpenEventW(EVENT_MODIFY_STATE, 0, w(&name).as_ptr());
            if !event.is_null() {
                SetEvent(event);
                CloseHandle(event);
            }
        } else {
            remove_old_exe();
        }
        read_battery(hwnd);
        SetTimer(hwnd, 1, 30_000, None);

        let mut msg: MSG = mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let tb = ST.with(|s| s.borrow().taskbar_msg);
    match msg {
        WM_TIMER => { remove_old_exe(); read_battery(hwnd); }
        WM_BATTERY => { update(((wp >> 9) & 1 != 0).then_some((wp as u8, (wp >> 8) & 1 != 0))); notify(NIM_MODIFY); }
        WM_TRAY => match lp as u32 {
            WM_LBUTTONUP => panel::toggle(),
            WM_RBUTTONUP => { panel::hide_now(); menu(hwnd) } // меню стопорит программу — анимация застыла бы на полпути
            _ => {}
        },
        m if m == tb && tb != 0 => notify(NIM_ADD),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

unsafe fn menu(hwnd: HWND) {
    let m = CreatePopupMenu();
    let auto = if autorun_get() { MF_CHECKED } else { MF_UNCHECKED };
    AppendMenuW(m, MF_STRING, ID_REFRESH, w("Обновить").as_ptr());
    AppendMenuW(m, MF_STRING, ID_RESET, w("Вернуть заводские настройки…").as_ptr());
    AppendMenuW(m, MF_STRING | auto, ID_AUTORUN, w("Запускать с Windows").as_ptr());
    AppendMenuW(m, MF_STRING, ID_UPDATE, w(&format!("Проверить обновления (v{VERSION})")).as_ptr());
    AppendMenuW(m, MF_SEPARATOR, 0, ptr::null());
    AppendMenuW(m, MF_STRING, ID_EXIT, w("Выход").as_ptr());
    let mut pt: POINT = mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd); // без этого меню не закрывается кликом мимо
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, ptr::null());
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(m);
    match cmd as usize {
        ID_REFRESH => read_battery(hwnd),
        ID_AUTORUN => autorun_set(!autorun_get()),
        ID_UPDATE => check_update(hwnd),
        ID_RESET => {
            let ask = "Вернуть заводские настройки текущего профиля мыши?

DPI, частота опроса, высота отрыва, сон и переключатели станут как с завода.";
            if message(hwnd, ask, MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2) == IDYES {
                panel::factory_reset();
            }
        }
        ID_EXIT => { notify(NIM_DELETE); PostQuitMessage(0); }
        _ => {}
    }
}

// Готовит иконку/подсказку по заряду в State; показывает их notify().
fn update(r: Option<(u8, bool)>) {
    ST.with(|s| {
        let mut s = s.borrow_mut();
        match r {
            Some((pct, charging)) => {
                let tip = format!("R5 Ultra: {pct}%{}", if charging { ", заряжается" } else { "" });
                set_icon(&mut s, make_icon(pct, charging));
                s.tip = tip.clone();
                s.last_tip = Some(tip);
            }
            None => match s.last_tip.clone() {
                Some(t) => s.tip = format!("{t} (мышь спит)"),
                None => {
                    set_icon(&mut s, make_icon(0, false));
                    s.tip = "R5 Ultra: мышь спит или выключена — пошевели её".into();
                }
            },
        }
    });
}

fn set_icon(s: &mut State, icon: HICON) {
    let old = mem::replace(&mut s.icon, icon);
    if !old.is_null() {
        unsafe { DestroyIcon(old) }; // трей держит свою копию иконки, нашу старую можно удалять
    }
}

fn notify(action: NOTIFY_ICON_MESSAGE) {
    ST.with(|s| unsafe {
        let s = s.borrow();
        let mut nid: NOTIFYICONDATAW = mem::zeroed();
        nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = s.hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = s.icon;
        for (d, c) in nid.szTip.iter_mut().zip(s.tip.encode_utf16().take(127)) {
            *d = c;
        }
        // при автозапуске панель задач бывает ещё не готова и NIM_ADD молча не проходит —
        // тогда иконку добавляем при следующем обновлении заряда
        if Shell_NotifyIconW(action, &nid) == 0 && action == NIM_MODIFY {
            Shell_NotifyIconW(NIM_ADD, &nid);
        }
    });
}

// ---------- мышь ----------

// Заряд читаем в фоне: спящая мышь отвечает не сразу, а окно в это время должно жить
fn read_battery(hwnd: HWND) {
    let hwnd = hwnd as isize;
    thread::spawn(move || {
        // панель сейчас говорит с мышью — не ждём её, иконка обновится в следующий раз
        let Ok(_l) = mouse::HID_LOCK.try_lock() else { return };
        let r = mouse::paths().into_iter().find_map(|p| {
            let r = mouse::Dev::open(&p)?.battery()?;
            mouse::remember(&p);
            Some(r)
        });
        let wp = r.map_or(0, |(pct, ch)| pct as usize | (ch as usize) << 8 | 1 << 9);
        unsafe { PostMessageW(hwnd as HWND, WM_BATTERY, wp, 0) };
    });
}

// Пути всех HID-интерфейсов мыши (донгл и провод).
fn hid_paths() -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    unsafe {
        let mut guid = mem::zeroed();
        HidD_GetHidGuid(&mut guid);
        let set = SetupDiGetClassDevsW(&guid, ptr::null(), ptr::null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        if set as isize == -1 {
            return out;
        }
        let mut i = 0;
        loop {
            let mut ifd: SP_DEVICE_INTERFACE_DATA = mem::zeroed();
            ifd.cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if SetupDiEnumDeviceInterfaces(set, ptr::null(), &guid, i, &mut ifd) == 0 {
                break;
            }
            i += 1;
            let mut need = 0u32;
            SetupDiGetDeviceInterfaceDetailW(set, &ifd, ptr::null_mut(), 0, &mut need, ptr::null_mut());
            if need == 0 {
                continue;
            }
            let mut buf = vec![0u64; need as usize / 8 + 1]; // u64 — ради выравнивания структуры
            let det = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*det).cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &ifd, det, need, ptr::null_mut(), ptr::null_mut()) == 0 {
                continue;
            }
            let p = ptr::addr_of!((*det).DevicePath) as *const u16;
            let mut len = 0;
            while *p.add(len) != 0 {
                len += 1;
            }
            let path = std::slice::from_raw_parts(p, len);
            if String::from_utf16_lossy(path).to_ascii_lowercase().contains("vid_373e&pid_004") {
                let mut v = path.to_vec();
                v.push(0);
                out.push(v);
            }
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    out
}

// ---------- иконка ----------

// Мышь пиксель-артом 16×16 в стиле KbBatteryTray: белый контур, две кнопки, под ними корпус.
// Заряд — корпус заливается снизу вверх, как уровень жидкости: зелёным (≤20% — красным), остальное серое.
// Зарядка — маленькая жёлтая молния в правом верхнем углу.
// shortcut: масштаб только целый (16→32), на 20/24 px рисунок 16 px по центру — мельче, зато чёткий.
// Строки корпуса под кнопками сверху вниз: (x, ширина) заливки.
const FILL: [(i32, i32); 7] = [(3, 9), (3, 9), (3, 9), (3, 9), (3, 9), (3, 9), (4, 7)];
const FILL_TOP: i32 = 7;

// Молния пиксель-артом 5×7.
const BOLT: [&str; 7] = ["...##", "..##.", ".##..", "#####", "..##.", ".##..", "##..."];

fn icon_pixels(s: i32, pct: u8, charging: bool) -> Vec<u32> {
    const WHITE: u32 = 0xFFFF_FFFF;
    const GREY: u32 = 0xFF6E_6E6E;
    const YELLOW: u32 = 0xFFFF_D60A;
    const DARK: u32 = 0xFF1E_1E1E;
    let lit = if pct <= 20 { 0xFFFF_3B30 } else { 0xFF34_C759 };
    let f = (s / 16).max(1);
    let o = (s - 16 * f) / 2;
    let mut px = vec![0u32; (s * s) as usize];
    let mut rect = |x: i32, y: i32, w: i32, h: i32, c: u32| {
        for yy in (o + y * f).max(0)..(o + (y + h) * f).min(s) {
            for xx in (o + x * f).max(0)..(o + (x + w) * f).min(s) {
                px[(yy * s + xx) as usize] = c;
            }
        }
    };
    // контур 11×14 (x 2..12, y 1..14), углы срезаны ступенькой
    rect(5, 1, 5, 1, WHITE);
    rect(3, 2, 2, 1, WHITE);
    rect(10, 2, 2, 1, WHITE);
    rect(7, 2, 1, 4, WHITE); // щель между кнопками
    rect(2, 3, 1, 10, WHITE);
    rect(12, 3, 1, 10, WHITE);
    rect(2, 6, 11, 1, WHITE); // низ кнопок
    rect(3, 13, 1, 1, WHITE);
    rect(11, 13, 1, 1, WHITE);
    rect(4, 14, 7, 1, WHITE);
    // сколько строк залито, считая снизу; любой ненулевой заряд — хотя бы одна
    let n = (FILL.len() * pct as usize).div_ceil(100);
    for (i, (x, w)) in FILL.into_iter().enumerate() {
        let on = FILL.len() - i <= n;
        rect(x, FILL_TOP + i as i32, w, 1, if on { lit } else { GREY });
    }
    if charging {
        let (bx, by) = (11, 0); // правый верхний угол, как бейдж
        let inb = |x: i32, y: i32| {
            (0..7).contains(&(y - by)) && (0..5).contains(&(x - bx))
                && BOLT[(y - by) as usize].as_bytes()[(x - bx) as usize] == b'#'
        };
        for y in -1..17 {
            for x in -1..17 {
                if inb(x, y) {
                    rect(x, y, 1, 1, YELLOW);
                } else if [(0, -1), (0, 1), (-1, 0), (1, 0)].iter().any(|&(dx, dy)| inb(x + dx, y + dy)) {
                    rect(x, y, 1, 1, DARK); // обводка, чтобы молния не сливалась с корпусом
                }
            }
        }
    }
    px
}

fn make_icon(pct: u8, charging: bool) -> HICON {
    unsafe {
        let s = GetSystemMetrics(SM_CXSMICON).max(16);
        let px = icon_pixels(s, pct, charging);
        let mut bi: BITMAPINFO = mem::zeroed();
        bi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = s;
        bi.bmiHeader.biHeight = -s; // сверху вниз
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let color = CreateDIBSection(ptr::null_mut(), &bi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        let mask = CreateBitmap(s, s, 1, 1, ptr::null()); // прозрачность берётся из альфа-канала
        let ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

// ---------- обновление ----------
// Только по кнопке в меню: смотрим последний релиз на GitHub, качаем exe и его подпись, подменяем себя и перезапускаемся.
// Подпись (ECDSA P-256 + SHA-256) сверяем с вшитым открытым ключом: даже со взломанным GitHub чужой exe не встанет.
// Закрытый ключ — только у автора (scripts/sign-release.ps1).
const RELEASE_PUB: &[u8] = include_bytes!("../release.pub");
// shortcut: качаем прямо в потоке окна — пару секунд иконка не реагирует; хватает, пока exe маленький.

fn download(url: &str, to: &std::path::Path) -> bool {
    let (u, f) = (w(url), w(&to.to_string_lossy()));
    unsafe {
        DeleteUrlCacheEntryW(u.as_ptr()); // иначе Windows может отдать старый ответ из кэша
        URLDownloadToFileW(ptr::null_mut(), u.as_ptr(), f.as_ptr(), 0, ptr::null_mut()) == 0
    }
}

fn message(hwnd: HWND, text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(hwnd, w(text).as_ptr(), w("Заряд мыши").as_ptr(), flags) }
}

fn check_update(hwnd: HWND) {
    let json = std::env::temp_dir().join("R5BatteryTray-latest.json");
    let tag = download(&format!("https://api.github.com/repos/{REPO}/releases/latest"), &json)
        .then(|| std::fs::read_to_string(&json).ok())
        .flatten()
        .and_then(|s| latest_tag(&s));
    let _ = std::fs::remove_file(&json);
    let Some(tag) = tag else {
        message(hwnd, "Не получилось проверить обновления. Есть интернет?", MB_ICONWARNING);
        return;
    };
    if !newer(&tag, VERSION) {
        message(hwnd, &format!("Стоит последняя версия v{VERSION}."), MB_ICONINFORMATION);
        return;
    }
    let ask = format!("Вышла новая версия {tag} (у тебя v{VERSION}). Обновить?");
    if message(hwnd, &ask, MB_YESNO | MB_ICONQUESTION) == IDYES {
        if let Err(e) = install() {
            message(hwnd, &format!("Не получилось обновиться: {e}"), MB_ICONWARNING);
        }
    }
}

// Качает новый exe рядом, подменяет текущий (запущенный exe Windows переименовать даёт) и перезапускает.
fn install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let new = exe.with_file_name("R5BatteryTray.new.exe");
    let old = exe.with_file_name("R5BatteryTray.old.exe");
    let url = format!("https://github.com/{REPO}/releases/latest/download/R5BatteryTray.exe");
    if !download(&url, &new) {
        return Err("файл не скачался".into());
    }
    // вместо exe может прийти страница с ошибкой — проверяем, что это программа
    let ok = std::fs::read(&new).map(|b| b.len() > 50_000 && b.starts_with(b"MZ")).unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&new);
        return Err("скачался не тот файл".into());
    }
    let sig_file = exe.with_file_name("R5BatteryTray.new.exe.sig");
    let signed = download(&format!("{url}.sig"), &sig_file)
        && match (std::fs::read(&new), std::fs::read(&sig_file)) {
            (Ok(data), Ok(sig)) => signature_ok(RELEASE_PUB, &data, &sig),
            _ => false,
        };
    let _ = std::fs::remove_file(&sig_file);
    if !signed {
        let _ = std::fs::remove_file(&new);
        return Err("подпись не сходится — это не официальная версия, ставить не буду".into());
    }
    let _ = std::fs::remove_file(&old);
    swap_and_start(&exe, &new, &old, || launch_update(&exe))?;
    notify(NIM_DELETE);
    unsafe { PostQuitMessage(0) };
    Ok(())
}

fn swap_and_start(exe: &std::path::Path, new: &std::path::Path, old: &std::path::Path,
                  start: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    std::fs::rename(exe, old).map_err(|e| e.to_string())?;
    let result = std::fs::rename(new, exe).map_err(|e| e.to_string()).and_then(|_| start());
    if let Err(reason) = result {
        return match std::fs::rename(old, exe) {
            Ok(()) => Err(format!("{reason}. Возвращена предыдущая версия.")),
            Err(e) => Err(format!("{reason}. Не удалось вернуть {}: {e}", old.display())),
        };
    }
    Ok(())
}

fn launch_update(exe: &std::path::Path) -> Result<(), String> {
    let name = format!("{READY}_{}", std::process::id());
    unsafe {
        let event = CreateEventW(ptr::null(), 1, 0, w(&name).as_ptr());
        if event.is_null() { return Err(std::io::Error::last_os_error().to_string()); }
        ST.with(|s| CloseHandle(s.borrow().mutex));
        let result = (|| {
            let mut child = std::process::Command::new(exe).env(READY, &name).spawn()
                .map_err(|e| format!("Новая версия не запустилась: {e}"))?;
            for _ in 0..100 {
                if child.try_wait().ok().flatten().is_some() {
                    return Err("Новая версия сразу закрылась".into());
                }
                if WaitForSingleObject(event, 100) == 0 { return Ok(()); }
            }
            // Останавливаем только что запущенную нами копию перед откатом.
            if child.kill().is_ok() { let _ = child.wait(); }
            Err("Новая версия не подтвердила запуск".into())
        })();
        CloseHandle(event);
        if result.is_err() {
            ST.with(|s| s.borrow_mut().mutex = CreateMutexW(ptr::null(), 1, w(SINGLE).as_ptr()));
        }
        result
    }
}

#[test]
fn failed_launch_restores_original() {
    let dir = std::env::temp_dir().join(format!("{READY}_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let (exe, new, old) = (dir.join("current"), dir.join("new"), dir.join("old"));
    std::fs::write(&exe, b"original").unwrap();
    std::fs::write(&new, b"update").unwrap();
    assert!(swap_and_start(&exe, &new, &old, || Err("failed".into())).is_err());
    assert_eq!(std::fs::read(&exe).unwrap(), b"original");
    assert!(swap_and_start(&exe, &new, &old, || unreachable!()).is_err());
    assert_eq!(std::fs::read(&exe).unwrap(), b"original");
    std::fs::remove_file(exe).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

fn signature_ok(pubkey: &[u8], data: &[u8], sig: &[u8]) -> bool {
    unsafe {
        let mut hash = [0u8; 32];
        if BCryptHash(BCRYPT_SHA256_ALG_HANDLE, ptr::null(), 0, data.as_ptr(), data.len() as u32, hash.as_mut_ptr(), 32) != 0 {
            return false;
        }
        let mut alg = ptr::null_mut();
        if BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_ECDSA_P256_ALGORITHM, ptr::null(), 0) != 0 {
            return false;
        }
        let mut key = ptr::null_mut();
        let mut ok = false;
        if BCryptImportKeyPair(alg, ptr::null_mut(), BCRYPT_ECCPUBLIC_BLOB, &mut key, pubkey.as_ptr(), pubkey.len() as u32, 0) == 0 {
            ok = BCryptVerifySignature(key, ptr::null(), hash.as_ptr(), 32, sig.as_ptr(), sig.len() as u32, 0) == 0;
            BCryptDestroyKey(key);
        }
        BCryptCloseAlgorithmProvider(alg, 0);
        ok
    }
}

// Старый exe остаётся после обновления; удалить получится, когда прежняя копия закроется.
fn remove_old_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_file_name("R5BatteryTray.old.exe"));
    }
}

fn latest_tag(json: &str) -> Option<String> {
    let rest = &json[json.find("\"tag_name\"")? + 10..];
    let rest = &rest[rest.find('"')? + 1..];
    Some(rest[..rest.find('"')?].to_string())
}

// «v0.3.0» новее «0.2.1»?
fn newer(tag: &str, current: &str) -> bool {
    let parse = |v: &str| v.trim_start_matches('v').split('.').map(|p| p.parse().unwrap_or(0)).collect::<Vec<u32>>();
    parse(tag) > parse(current)
}

// ---------- автозапуск ----------

// Сырое значение из HKCU\<key>; None — нет
fn reg_read(key: &str, name: &str) -> Option<Vec<u8>> {
    unsafe {
        let mut k: HKEY = ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w(key).as_ptr(), 0, KEY_QUERY_VALUE, &mut k) != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u8; 4096];
        let mut n = buf.len() as u32;
        let ok = RegQueryValueExW(k, w(name).as_ptr(), ptr::null(), ptr::null_mut(), buf.as_mut_ptr(), &mut n) == ERROR_SUCCESS;
        RegCloseKey(k);
        ok.then(|| { buf.truncate(n as usize); buf })
    }
}

fn exe_cmd() -> Vec<u16> {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    w(&format!("\"{}\"", String::from_utf16_lossy(&buf[..n])))
}

// Галочка горит, только если Windows и правда нас запустит: путь — этот exe
// и автозапуск не выключен в Диспетчере задач (там первый байт нечётный = выключен)
fn autorun_get() -> bool {
    !autorun_disabled() && reg_read(RUN_KEY, APP).is_some_and(|v| v == exe_bytes())
}

fn autorun_disabled() -> bool {
    reg_read(STARTUP_APPROVED, APP).is_some_and(|v| v.first().is_some_and(|b| b & 1 == 1))
}

fn exe_bytes() -> Vec<u8> {
    exe_cmd().iter().flat_map(|c| c.to_le_bytes()).collect()
}

// Exe перенесли в другую папку — автозапуск смотрел бы на старый путь; поправляем молча
fn autorun_fix_path() {
    // отладочная сборка из target\ не должна перехватывать автозапуск
    if !cfg!(debug_assertions) && !autorun_disabled() && reg_read(RUN_KEY, APP).is_some_and(|v| v != exe_bytes()) {
        autorun_set(true);
    }
}

fn autorun_set(on: bool) {
    unsafe {
        let mut k: HKEY = ptr::null_mut();
        if RegCreateKeyExW(HKEY_CURRENT_USER, w(RUN_KEY).as_ptr(), 0, ptr::null(), 0, KEY_SET_VALUE,
            ptr::null(), &mut k, ptr::null_mut()) != ERROR_SUCCESS
        {
            return;
        }
        if on {
            let val = exe_cmd();
            RegSetValueExW(k, w(APP).as_ptr(), 0, REG_SZ, val.as_ptr() as *const u8, (val.len() * 2) as u32);
        } else {
            RegDeleteValueW(k, w(APP).as_ptr());
        }
        RegCloseKey(k);
        // сняли запрет из Диспетчера задач: без записи там автозапуск считается включённым
        if on && RegOpenKeyExW(HKEY_CURRENT_USER, w(STARTUP_APPROVED).as_ptr(), 0, KEY_SET_VALUE, &mut k) == ERROR_SUCCESS {
            RegDeleteValueW(k, w(APP).as_ptr());
            RegCloseKey(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn signature_check() {
        // одноразовый тестовый ключ, подпись сделана .NET ECDsaCng — как в sign-release.ps1
        let pubk = unhex("4543533120000000045c965b062a2ee5d043b343040748bbe0fa178354c354c19ed5e67e691fd7a2eceeb80dad190444672295719a10b33f928ae4a780e16430c5d4d252ece433cf");
        let sig = unhex("3427ebe0cc59a334f43be37761254ed02b3abfa231795d0447f937a15df42dc584319dad480609779b913305791525e300ec7f514835d3b62372a6a2bde1eea8");
        assert!(signature_ok(&pubk, b"KbBatteryTray test", &sig));
        assert!(!signature_ok(&pubk, b"KbBatteryTray tesT", &sig)); // подменённый файл
        assert!(!signature_ok(RELEASE_PUB, b"KbBatteryTray test", &sig)); // чужой ключ
        assert!(!signature_ok(&pubk, b"KbBatteryTray test", &sig[..10])); // обрезанная подпись
        assert_eq!(RELEASE_PUB.len(), 72);
    }

    #[test]
    fn update_version_logic() {
        let json = r#"{"url":"x","tag_name":"v0.3.0","name":"0.3.0"}"#;
        assert_eq!(latest_tag(json).as_deref(), Some("v0.3.0"));
        assert_eq!(latest_tag("{}"), None);
        assert!(newer("v0.3.0", "0.2.0"));
        assert!(newer("v0.10.0", "0.9.9"));
        assert!(!newer("v0.2.0", "0.2.0"));
        assert!(!newer("v0.1.5", "0.2.0"));
    }

    // Превью всех состояний на тёмном фоне трея: cargo test preview -- --ignored, смотреть preview.bmp
    #[test]
    #[ignore]
    fn preview() {
        let states = [(0, false), (15, false), (60, false), (100, false), (15, true), (60, true)];
        let sizes = [16, 20, 24, 32];
        let (cell, pad) = (128usize, 8usize);
        let (w, h) = (states.len() * (cell + pad) + pad, sizes.len() * (cell + pad) + pad);
        let mut img = vec![0x2020_20u32; w * h];
        for (r, &s) in sizes.iter().enumerate() {
            for (c, &(pct, ch)) in states.iter().enumerate() {
                let px = icon_pixels(s, pct, ch);
                for y in 0..cell {
                    for x in 0..cell {
                        let p = px[(y * s as usize / cell) * s as usize + x * s as usize / cell];
                        if p >> 24 != 0 {
                            img[(pad + r * (cell + pad) + y) * w + pad + c * (cell + pad) + x] = p & 0xFF_FFFF;
                        }
                    }
                }
            }
        }
        let row = (w * 3 + 3) & !3;
        let mut f = Vec::new();
        f.extend(b"BM");
        f.extend(((54 + row * h) as u32).to_le_bytes());
        f.extend([0u8; 4]);
        f.extend(54u32.to_le_bytes());
        f.extend(40u32.to_le_bytes());
        f.extend((w as i32).to_le_bytes());
        f.extend((-(h as i32)).to_le_bytes());
        f.extend(1u16.to_le_bytes());
        f.extend(24u16.to_le_bytes());
        f.extend([0u8; 24]);
        for y in 0..h {
            for x in 0..w {
                f.extend(&img[y * w + x].to_le_bytes()[..3]);
            }
            f.resize(f.len() + row - w * 3, 0);
        }
        std::fs::write("preview.bmp", f).unwrap();
    }

    #[test]
    fn fill_grows_with_charge() {
        let green = |pct| icon_pixels(16, pct, false).iter().filter(|&&c| c == 0xFF34_C759).count();
        assert_eq!(green(0), 0);
        assert!(green(30) < green(60) && green(60) < green(100));
    }
}
