mod addons;
mod applog;
mod backup;
mod comments;
mod config_store;
mod connect_code;
mod emoji_font;
mod fonts;
mod image_check;
mod local_translate;
mod obs_bridge;
mod preflight;
mod stats;
mod support_thread;
mod tts;
mod voice;
mod window_size;
pub mod updater;

use config_store::ConfigStore;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

/// オーバーレイの「最前面取り直し」を、リアクションが実際に飛んできた直後だけ
/// 高頻度(150ms間隔)に切り替えるための共有状態。
///
/// 背景: フルスクリーンで動かしつつ「常に最前面」に設定してあるゲーム(多くの
/// 配信ソフト・チャットオーバーレイツールが対象とする一般的な設定)は、ゲーム
/// 自身も定期的に自分のウィンドウを最前面へ再主張してくることがある。以前は
/// 2秒おきの固定間隔でしか取り直していなかったため、ちょうどリアクションの
/// アニメーション再生中(2〜5秒程度)にゲーム側の再主張が割り込むと、その間
/// オーバーレイが裏に回ってアニメーションが見えなくなる、という報告があった。
/// リアクションが飛んできた瞬間から数秒間だけ取り直し間隔を大幅に短くすることで、
/// アニメーション再生中に裏へ回ってしまう確率を下げる(常時150ms間隔にしないのは、
/// SetWindowPos相当の呼び出しを無駄に高頻度で回し続けるのを避けるため)。
///
/// 注意: これでも「DirectX排他フルスクリーン」(borderless windowedではなく、
/// ゲームがディスプレイを直接専有する昔ながらのフルスクリーンモード)で動いている
/// ゲームの上には、原理上どんなツールを使っても重ねて表示できない(OS標準の
/// スクリーンショットツールやDiscordのオーバーレイ等、他のツールも同じ制約を
/// 受ける)。その場合はゲーム側の設定を「ボーダレスウィンドウ」等に変更する
/// 必要がある(使い方ガイド参照)。
struct TopmostReasserter {
    burst_until: Mutex<Instant>,
}

impl TopmostReasserter {
    fn new() -> Self {
        // Instant::now()より前の値を初期値にしたいだけなので、生成直後の
        // "now"をそのまま入れておけば(=burst期間なし)十分。
        Self {
            burst_until: Mutex::new(Instant::now()),
        }
    }

    /// リアクション送出時に呼ぶ。向こう`dur`の間、高頻度取り直しモードに入る
    /// (既に高頻度モード中に新しいリアクションが来た場合は、その分だけ延長される)。
    fn bump(&self, dur: Duration) {
        let mut until = self.burst_until.lock().unwrap();
        let new_until = Instant::now() + dur;
        if new_until > *until {
            *until = new_until;
        }
    }

    fn is_bursting(&self) -> bool {
        Instant::now() < *self.burst_until.lock().unwrap()
    }
}

// 注意: option_env!/env! はコンパイル時(ビルド時)に環境変数を埋め込むマクロ。
// 以前はstd::env::var(実行時に読む)を使っていたため、「ビルド時にset REACTION_RELAY_HOST=...
// してからnpm run buildする」という手順書の説明と実際の挙動が食い違っていた
// (エクスプローラーからexeをダブルクリックした場合、ビルド時のコマンドプロンプトの環境変数は
// 一切引き継がれないため、常にダミー値relay.example.invalidにフォールバックしてしまい、
// 配信者アプリがずっと「未接続」になる原因になっていた)。ビルド時の値をexeに焼き込むことで、
// 配布後は誰の環境で実行しても正しいアドレスに繋がるようにする。
fn default_relay_host() -> String {
    option_env!("REACTION_RELAY_HOST")
        .unwrap_or("relay.example.invalid")
        .to_string()
}

fn default_relay_port() -> u16 {
    option_env!("REACTION_RELAY_PORT")
        .and_then(|s| s.parse().ok())
        .unwrap_or(39200)
}

/// 設定で選んだモニターの識別子(Monitor::name()の値。取得できない環境向けの
/// フォールバックとして"monitor-{index}"形式も許容する)から、実際の位置・
/// サイズを解決する。該当するモニターが見つからない場合(未設定/切断済みなど)は
/// 主モニターにフォールバックし、それも取れない場合は既定サイズを使う。
///
/// リアクションが「メインモニターだけに出てきてほしい」という要望に応えるため、
/// 既定(未設定)では常に主モニターを使う。ユーザーが明示的に別のモニターを
/// 選んだ場合のみそちらを使う。
fn resolve_overlay_monitor(
    app: &tauri::AppHandle,
    monitor_id: Option<&str>,
) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    if let Some(id) = monitor_id {
        if let Ok(monitors) = app.available_monitors() {
            for (i, m) in monitors.iter().enumerate() {
                let matches = m.name().map(|n| n.as_str()) == Some(id)
                    || format!("monitor-{i}") == id;
                if matches {
                    return (*m.position(), *m.size());
                }
            }
        }
    }
    match app.primary_monitor() {
        Ok(Some(m)) => (*m.position(), *m.size()),
        _ => (PhysicalPosition::new(0, 0), PhysicalSize::new(1920, 1080)),
    }
}

/// 「モニターの一部の範囲だけに表示する」機能用。選んだモニターに対する
/// 割合(0.0〜1.0)で範囲を持つ(解像度・モニター構成が変わっても壊れにくい
/// ようにするため、絶対ピクセル値ではなく割合で保存している)。
#[derive(Clone, Copy)]
struct RegionSpec {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl RegionSpec {
    /// 位置(0.0〜0.95)・サイズ(位置から見てモニターをはみ出さない範囲)に
    /// クランプする。呼び出し元(read_overlay_region/set_overlay_region)の
    /// どちらからも同じ規則で丸めるための共通処理。
    fn clamped(x: f64, y: f64, width: f64, height: f64) -> Self {
        let x = x.clamp(0.0, 0.95);
        let y = y.clamp(0.0, 0.95);
        let width = width.clamp(0.05, 1.0 - x);
        let height = height.clamp(0.05, 1.0 - y);
        Self { x, y, width, height }
    }
}

/// ConfigStoreに保存されている「表示範囲」設定を読む。無効化されている
/// (overlayRegionEnabledがtrueでない)場合はNoneを返し、呼び出し側は
/// モニター全体を使う(=従来通りの挙動)。
fn read_overlay_region(store: &ConfigStore) -> Option<RegionSpec> {
    let enabled = store
        .get("overlayRegionEnabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return None;
    }
    let x = store.get("overlayRegionX").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y = store.get("overlayRegionY").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let width = store
        .get("overlayRegionWidth")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let height = store
        .get("overlayRegionHeight")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    Some(RegionSpec::clamped(x, y, width, height))
}

/// モニター全体の位置・サイズに対して、表示範囲(region。Noneならモニター
/// 全体をそのまま使う)を適用し、オーバーレイウィンドウに実際に設定すべき
/// 位置・サイズを計算する。
fn apply_overlay_region(
    monitor_pos: PhysicalPosition<i32>,
    monitor_size: PhysicalSize<u32>,
    region: Option<RegionSpec>,
) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let Some(r) = region else {
        return (monitor_pos, monitor_size);
    };
    let x = monitor_pos.x + (monitor_size.width as f64 * r.x).round() as i32;
    let y = monitor_pos.y + (monitor_size.height as f64 * r.y).round() as i32;
    let width = ((monitor_size.width as f64 * r.width).round() as u32).max(50);
    let height = ((monitor_size.height as f64 * r.height).round() as u32).max(50);
    (PhysicalPosition::new(x, y), PhysicalSize::new(width, height))
}

/// 今の設定(表示モニター・表示範囲)から、オーバーレイウィンドウが本来
/// あるべき位置・サイズを計算する。
fn overlay_target_geometry(app: &tauri::AppHandle) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let store = app.state::<ConfigStore>();
    let saved_monitor_id = store
        .get("overlayMonitorId")
        .and_then(|v| v.as_str().map(String::from));
    let (monitor_pos, monitor_size) = resolve_overlay_monitor(app, saved_monitor_id.as_deref());
    apply_overlay_region(monitor_pos, monitor_size, read_overlay_region(&store))
}

/// 最前面に出し直す(他の「常に最前面」のウィンドウに抜かれていたら取り返す)。
///
/// 重要: 以前は`win.set_always_on_top(true)`を定期的に呼んでいたが、tauri(tao)は
/// 「最前面」の指定が変わった時しかWindowsに伝えない(すでにtrueなら何もしない)
/// ため、2秒おき・150msおきの取り直しが実際には一度も効いていなかった。
/// 長く起動していると、後から最前面になったゲームや配信ソフトの窓の裏に
/// リアクションが隠れたままになる不具合の原因。Win32のSetWindowPos(HWND_TOPMOST)を
/// 直接呼ぶ。別スレッドから呼ぶので、待たずに頼むだけにする(SWP_ASYNCWINDOWPOS)。
pub(crate) fn reassert_topmost(win: &tauri::WebviewWindow) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOPMOST, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
        };
        // tauriが使っているwindowsクレートとこちらのものは版が違うことがあるので、
        // HWNDは数値にしてから渡す
        if let Ok(h) = win.hwnd() {
            let hwnd = HWND(h.0 as isize as *mut core::ffi::c_void);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
                );
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = win.set_always_on_top(true);
}

/// タスクバーのボタンを消し直す(オーバーレイ・デスクトップの字幕・レス一覧・流れるコメント)。
///
/// 経緯: tauri(tao)の`.skip_taskbar(true)`は、窓を「タスクバーに出す窓」(WS_EX_APPWINDOW)のまま
/// タスクバーに「このボタンを消して」と頼むだけ。最前面・クリック透過などを変えるたびに、taoは
/// 窓の種類を書き直す(APPWINDOWも付け直す)ので、押しても何も出ない「ReaCast」のボタンが
/// 3つ並ぶことがあった。窓の種類はtaoが毎回書き直してしまうので、自分では変えられない。
/// そこで、窓の設定を変えた後と、2秒おきの見直しの中の30秒ごとに、消すように頼み直す。
pub(crate) fn keep_off_taskbar(win: &tauri::WebviewWindow) {
    let _ = win.set_skip_taskbar(true);
}

/// オーバーレイウィンドウが本来の位置・サイズからずれていたら戻す。
///
/// 経緯: マルチモニター環境でPCがスリープすると、その間にモニターの電源が
/// 切れて「接続が外れた」扱いになり、Windowsがそのモニター上のウィンドウを
/// 別のモニターへ移したり位置をずらしたりする。オーバーレイの位置・サイズは
/// 起動時と設定変更時にしか合わせていなかったため、スリープ明けにオーバーレイが
/// ずれたまま戻らず、「アプリは操作できるのに正面のモニターに絵文字が出ない
/// (モニターの端に何かチラチラ見えるだけ)」という報告があった(トリプル
/// モニター環境、1〜2日起動しっぱなしの時に発生)。最前面の取り直しと同じ
/// スレッドから定期的に呼び、ずれていれば設定どおりの場所へ戻す。
fn realign_overlay_window(app: &tauri::AppHandle, win: &tauri::WebviewWindow) {
    let (pos, size) = overlay_target_geometry(app);
    let (Ok(cur_pos), Ok(cur_size)) = (win.outer_position(), win.outer_size()) else {
        return;
    };
    // Windows側の丸め等でわずかにずれるだけなら何もしない(毎回動かし直さない)。
    const TOLERANCE_PX: i64 = 2;
    let off = |a: i64, b: i64| (a - b).abs() > TOLERANCE_PX;
    let moved = off(cur_pos.x.into(), pos.x.into()) || off(cur_pos.y.into(), pos.y.into());
    let resized = off(cur_size.width.into(), size.width.into())
        || off(cur_size.height.into(), size.height.into());
    if moved || resized {
        let _ = win.set_position(tauri::Position::Physical(pos));
        let _ = win.set_size(tauri::Size::Physical(size));
    }
}

/// OBSのリアクションの画面が、自分の画面(オーバーレイ)と同じ大きさの場所で動かして縮めて映すための
/// 大きさを、窓の本当の大きさに合わせる。今までは画面(overlay.js)が読み込まれた時と大きさが変わった
/// 時にだけ送っていたので、起動直後(アップデートの後など)に窓が本来の大きさになる前の値が残ると、
/// OBSの絵文字の大きさが変わってしまうことがあった。2秒おきに確かめて、ずれていたら直す
fn sync_stage_size(app: &tauri::AppHandle, win: &tauri::WebviewWindow) {
    let (Ok(size), Ok(scale)) = (win.inner_size(), win.scale_factor()) else {
        return;
    };
    if scale <= 0.0 || size.width < 100 || size.height < 100 {
        return;
    }
    // 画面の中の大きさ(CSSのpx。overlay.jsのinnerWidth/innerHeightと同じ)
    let (w, h) = ((size.width as f64 / scale).round(), (size.height as f64 / scale).round());
    let bridge = app.state::<obs_bridge::ObsBridge>();
    let (cw, ch) = bridge.stage_size();
    if (cw - w).abs() > 1.0 || (ch - h).abs() > 1.0 {
        bridge.set_stage_size(w, h);
    }
}

/// デスクトップに出すレス一覧の窓のラベル(OBSの画面キャプチャで配信する人向け)
pub(crate) const DESKTOP_LIST_LABEL: &str = "dlist";

/// 「ウィンドウにする」のコメント一覧を、上の帯の「ー」で小さな札だけにしている間はtrue。
/// この窓はタスクバーにボタンが無いので、Windowsの最小化だと戻せなくなる。代わりに窓を札の
/// 大きさまで縮め、札を押すと元の大きさに戻す(起動し直すと元の大きさから)
pub(crate) static LIST_COLLAPSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn list_collapsed() -> bool {
    LIST_COLLAPSED.load(std::sync::atomic::Ordering::SeqCst)
}

/// たたんだ時の札の大きさ(画面の中の大きさ。comments.htmlの#mini と合わせる)
const LIST_MINI_SIZE: (f64, f64) = (168.0, 30.0);

/// デスクトップ字幕ウィンドウ(コメント機能)の位置・サイズ。コメント一覧をたたんでいる間は
/// 左上を同じ場所にしたまま、札の大きさにする
fn subtitle_target_geometry(app: &tauri::AppHandle, list: bool) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let (pos, size) = subtitle_full_geometry(app, list);
    if !(list && list_collapsed()) {
        return (pos, size);
    }
    let scale = app
        .get_webview_window(DESKTOP_LIST_LABEL)
        .and_then(|w| w.scale_factor().ok())
        .filter(|s| *s > 0.0)
        .unwrap_or(1.0);
    let w = ((LIST_MINI_SIZE.0 * scale).round() as u32).min(size.width.max(1));
    let h = ((LIST_MINI_SIZE.1 * scale).round() as u32).min(size.height.max(1));
    (pos, PhysicalSize::new(w, h))
}

/// デスクトップ字幕ウィンドウ(コメント機能)の本来の位置・サイズ。
/// list: trueならデスクトップのレス一覧の窓。
pub(crate) fn subtitle_full_geometry(app: &tauri::AppHandle, list: bool) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let s = app.state::<Arc<comments::CommentEngine>>().settings();
    let (rect, x, y, w, h) = if list {
        (s.desktop_list_rect, s.desktop_list_x, s.desktop_list_y, s.desktop_list_width, s.desktop_list_height)
    } else {
        (s.desktop_rect, s.desktop_x, s.desktop_y, s.desktop_width, s.desktop_height)
    };
    // マウスで動かして決めた位置があればそれを使う。ただし、その位置が今あるどのモニターの
    // 上にも無い(モニターを外した・並びや解像度を変えた)時は、画面の外に出て見えなく
    // なるので、既定の位置に出す
    if let Some(r) = rect {
        let size = PhysicalSize::new(r.width.max(50), r.height.max(30));
        let cx = r.x as i64 + size.width as i64 / 2;
        let cy = r.y as i64 + size.height as i64 / 2;
        let on_screen = app.available_monitors().map_or(true, |ms| {
            ms.iter().any(|m| {
                let (p, z) = (m.position(), m.size());
                cx >= p.x as i64 && cx < p.x as i64 + z.width as i64 && cy >= p.y as i64 && cy < p.y as i64 + z.height as i64
            })
        });
        if on_screen {
            return (PhysicalPosition::new(r.x, r.y), size);
        }
    }
    let (monitor_pos, monitor_size) = resolve_overlay_monitor(app, s.desktop_monitor_id.as_deref());
    let region = RegionSpec::clamped(x, y, w, h);
    apply_overlay_region(monitor_pos, monitor_size, Some(region))
}

/// デスクトップ字幕・デスクトップのレス一覧のウィンドウを、設定と取得状態に合わせて
/// 作る/閉じる/動かす。「デスクトップに表示する」がONで、かつコメントの取得中(または
/// 位置の調整中・テスト表示の直後)の間だけウィンドウを作る(使っていない間は
/// WebViewを1つも増やさない=軽さ優先)。
/// ウィンドウを作るので、メインスレッド以外(async指定のコマンド等)から呼ぶこと。
pub(crate) fn sync_subtitle_window(app: &tauri::AppHandle) {
    sync_desktop_window(app, false);
    sync_desktop_window(app, true);
    sync_nico_window(app);
}

/// デスクトップに出す流れるコメントの窓のラベル
const DESKTOP_NICO_LABEL: &str = "dnico";

/// デスクトップの流れるコメントの窓の位置・大きさ(モニターと割合の指定どおり)
fn nico_target_geometry(app: &tauri::AppHandle) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let s = app.state::<Arc<comments::CommentEngine>>().settings();
    let monitor = s.desktop_nico_monitor_id.as_deref().or(s.desktop_monitor_id.as_deref());
    let (monitor_pos, monitor_size) = resolve_overlay_monitor(app, monitor);
    let region = RegionSpec::clamped(s.desktop_nico_x, s.desktop_nico_y, s.desktop_nico_width, s.desktop_nico_height);
    apply_overlay_region(monitor_pos, monitor_size, Some(region))
}

/// 流れるコメントの窓を、設定と取得状態に合わせて作る/閉じる/動かす(sync_desktop_windowと同じ考え方)。
/// クリックはいつも下の窓に透過する
fn sync_nico_window(app: &tauri::AppHandle) {
    let engine = app.state::<Arc<comments::CommentEngine>>();
    let wanted = engine.desktop_nico_wanted();
    let topmost = engine.settings().desktop_topmost;
    match (wanted, app.get_webview_window(DESKTOP_NICO_LABEL)) {
        (false, Some(win)) => {
            let _ = win.destroy();
        }
        (true, Some(win)) => {
            let _ = win.set_always_on_top(topmost);
            let (pos, size) = nico_target_geometry(app);
            let _ = win.set_position(tauri::Position::Physical(pos));
            let _ = win.set_size(tauri::Size::Physical(size));
            keep_off_taskbar(&win);
        }
        (true, None) => {
            let (pos, size) = nico_target_geometry(app);
            let built = WebviewWindowBuilder::new(app, DESKTOP_NICO_LABEL, WebviewUrl::App("nico.html".into()))
                .additional_browser_args(WEBVIEW_ARGS)
                .title("ReaCast 流れるコメント")
                .decorations(false)
                .transparent(true)
                .always_on_top(topmost)
                .skip_taskbar(true)
                .resizable(false)
                .shadow(false)
                .visible(true)
                .focused(false)
                .build();
            match built {
                Ok(win) => {
                    let _ = win.set_position(tauri::Position::Physical(pos));
                    let _ = win.set_size(tauri::Size::Physical(size));
                    let _ = win.set_ignore_cursor_events(true);
                    keep_off_taskbar(&win);
                }
                Err(e) => log::warn!("デスクトップの流れるコメントの窓の作成に失敗しました: {e}"),
            }
        }
        (false, None) => {}
    }
}

fn desktop_label(list: bool) -> &'static str {
    if list { DESKTOP_LIST_LABEL } else { "subtitle" }
}

fn sync_desktop_window(app: &tauri::AppHandle, list: bool) {
    let engine = app.state::<Arc<comments::CommentEngine>>();
    let wanted = if list { engine.desktop_list_wanted() } else { engine.desktop_wanted() };
    let adjusting = engine.adjusting(list);
    let existing = app.get_webview_window(desktop_label(list));
    match (wanted, existing) {
        (false, Some(win)) => {
            let _ = win.destroy();
        }
        (true, Some(win)) => {
            // 位置の調整中はマウスで掴めるようにし、それ以外はクリックを透過する
            // (コメント一覧を「ウィンドウにする」がONの時は、いつもマウスで操作できる)
            let interactive = list && engine.settings().desktop_list_interactive;
            let _ = win.set_ignore_cursor_events(!adjusting && !interactive);
            if list {
                // 「ウィンドウにする」をOFFにした・位置の調整を始めた時は、たたんだのを元に戻す
                if (!interactive || adjusting) && list_collapsed() {
                    LIST_COLLAPSED.store(false, std::sync::atomic::Ordering::SeqCst);
                    let _ = win.emit("dlist:collapsed", false);
                }
                let _ = win.emit("dlist:interactive", interactive);
            }
            let _ = win.set_always_on_top(engine.settings().desktop_topmost || adjusting);
            keep_off_taskbar(&win);
            if !adjusting && !(list && list_moving_now()) {
                let (pos, size) = subtitle_target_geometry(app, list);
                let _ = win.set_position(tauri::Position::Physical(pos));
                let _ = win.set_size(tauri::Size::Physical(size));
            }
        }
        (true, None) => {
            if let Err(e) = create_subtitle_window(app, list) {
                log::warn!("デスクトップ{}ウィンドウの作成に失敗しました: {e}", if list { "のレス一覧" } else { "字幕" });
            }
        }
        (false, None) => {}
    }
}

fn create_subtitle_window(app: &tauri::AppHandle, list: bool) -> tauri::Result<()> {
    let (pos, size) = subtitle_target_geometry(app, list);
    // 字幕の画面(subtitle.html)・レス一覧の画面(comments.html)はOBSのブラウザソースと
    // 同じファイル。Tauriの中で開かれた時も、OBSと同じくobs_bridgeのWebSocketから
    // 受け取る(表示のタイミングをOBS側と完全に揃えるため)。
    let topmost = app.state::<Arc<comments::CommentEngine>>().settings().desktop_topmost;
    let (page, title) = if list { ("comments.html", "ReaCast レス一覧") } else { ("subtitle.html", "ReaCast 字幕") };
    let win = WebviewWindowBuilder::new(app, desktop_label(list), WebviewUrl::App(page.into()))
        .additional_browser_args(WEBVIEW_ARGS)
        .title(title)
        .decorations(false)
        .transparent(true)
        .always_on_top(topmost || app.state::<Arc<comments::CommentEngine>>().adjusting(list))
        .skip_taskbar(true)
        // 位置の調整中に右下を掴んで大きさを変えられるようにする(枠なしなので、
        // 普段はOSの枠からは大きさを変えられない)
        .resizable(true)
        .shadow(false)
        .visible(true)
        .focused(false)
        .build()?;
    win.set_position(tauri::Position::Physical(pos))?;
    win.set_size(tauri::Size::Physical(size))?;
    let adjusting = app.state::<Arc<comments::CommentEngine>>().adjusting(list);
    let interactive = list && app.state::<Arc<comments::CommentEngine>>().settings().desktop_list_interactive;
    let _ = win.set_ignore_cursor_events(!adjusting && !interactive);
    keep_off_taskbar(&win);
    Ok(())
}

/// デスクトップ字幕ウィンドウのずれを直す(realign_overlay_windowと同じ理由)。
/// 「ウィンドウにする」にしたコメント一覧を、最後にマウスで動かした時刻(ミリ秒)。
/// 動かしている最中に、決めてある位置へ戻してしまわないように使う
pub(crate) static LIST_MOVED_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn list_moving_now() -> bool {
    let at = LIST_MOVED_AT_MS.load(std::sync::atomic::Ordering::SeqCst);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    now.saturating_sub(at) < 3000
}

fn realign_subtitle_window(app: &tauri::AppHandle, win: &tauri::WebviewWindow, list: bool) {
    // マウスで動かしている最中は戻さない
    if app.state::<Arc<comments::CommentEngine>>().adjusting(list) || (list && list_moving_now()) {
        return;
    }
    let (pos, size) = subtitle_target_geometry(app, list);
    let (Ok(cur_pos), Ok(cur_size)) = (win.outer_position(), win.outer_size()) else {
        return;
    };
    const TOLERANCE_PX: i64 = 2;
    let off = |a: i64, b: i64| (a - b).abs() > TOLERANCE_PX;
    if off(cur_pos.x.into(), pos.x.into())
        || off(cur_pos.y.into(), pos.y.into())
        || off(cur_size.width.into(), size.width.into())
        || off(cur_size.height.into(), size.height.into())
    {
        let _ = win.set_position(tauri::Position::Physical(pos));
        let _ = win.set_size(tauri::Size::Physical(size));
    }
}

/// コメント読み上げ・字幕の設定ウィンドウを開く(開いていれば前面に出す)。
/// setup: かんたんセットアップ(最初の案内)を出す(コントロールパネルの「セットアップを始める」)
#[tauri::command(async)]
fn open_comment_settings(app: tauri::AppHandle, setup: Option<bool>) -> Result<(), String> {
    let setup = setup.unwrap_or(false);
    let existed = app.get_webview_window("commentSettings").is_some();
    open_comment_settings_window(&app, setup).map_err(|e| e.to_string())?;
    if setup && existed {
        let _ = app.emit_to("commentSettings", "settings:setup", ());
    }
    Ok(())
}

/// 視聴者アンケートの状態をOBSの画面(poll.html)に送る(control.jsから。nullで消す)
#[tauri::command]
fn obs_set_poll(app: tauri::AppHandle, state: Option<serde_json::Value>) {
    app.state::<obs_bridge::ObsBridge>().set_poll(state);
}

/// リアクションの統計・盛り上がりマーカーの窓(stats.html)。
/// 窓を作るコマンドは必ずasyncにする(同期のコマンドで作ると、Windowsでは真っ白な窓のまま固まる)
#[tauri::command(async)]
fn open_stats_window(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("stats") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return Ok(());
    }
    let (w, h) = window_size::saved(&app, "stats", (640.0, 720.0), (420.0, 360.0));
    let win = WebviewWindowBuilder::new(&app, "stats", WebviewUrl::App("stats.html".into()))
        .additional_browser_args(WEBVIEW_ARGS)
        .title("ReaCast - 統計・盛り上がりマーカー")
        .inner_size(w, h)
        .min_inner_size(420.0, 360.0)
        .build()
        .map_err(|e| e.to_string())?;
    window_size::track(&win);
    Ok(())
}

fn open_comment_settings_window(app: &tauri::AppHandle, setup: bool) -> tauri::Result<()> {
    if let Some(win) = app.get_webview_window("commentSettings") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return Ok(());
    }
    let page = if setup { "comment_settings.html?setup=1" } else { "comment_settings.html" };
    let (w, h) = window_size::saved(app, "commentSettings", (760.0, 820.0), (520.0, 400.0));
    let win = WebviewWindowBuilder::new(app, "commentSettings", WebviewUrl::App(page.into()))
        .additional_browser_args(WEBVIEW_ARGS)
        .title("ReaCast - コメント読み上げ・字幕")
        // コントロールパネル(ReaCastのアイコン)と見分けられるよう、この窓だけ別のアイコン
        .icon(tauri::image::Image::from_bytes(include_bytes!("../icons/comment-settings.png"))?)?
        .inner_size(w, h)
        .min_inner_size(520.0, 400.0)
        .build()?;
    window_size::track(&win);
    Ok(())
}

#[derive(serde::Serialize)]
struct MonitorInfo {
    id: String,
    label: String,
    #[serde(rename = "isPrimary")]
    is_primary: bool,
}

/// 設定パネルの「表示モニター」欄用。今つながっている全モニターの一覧を返す。
#[tauri::command]
fn list_monitors(app: tauri::AppHandle) -> Vec<MonitorInfo> {
    let primary_pos = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| *m.position());
    let monitors = app.available_monitors().unwrap_or_default();
    monitors
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let id = m.name().cloned().unwrap_or_else(|| format!("monitor-{i}"));
            let size = m.size();
            let pos = m.position();
            let is_primary = primary_pos.map(|p| p == *pos).unwrap_or(i == 0);
            MonitorInfo {
                label: format!(
                    "モニター{}: {}x{}{}",
                    i + 1,
                    size.width,
                    size.height,
                    if is_primary { "(メイン)" } else { "" }
                ),
                id,
                is_primary,
            }
        })
        .collect()
}

/// オーバーレイを表示するモニターを切り替える。選択をConfigStoreに保存し、
/// 既に開いているオーバーレイウィンドウの位置・サイズもその場で更新する。
/// monitor_idがNone(または一覧に無い値)の場合は「メインモニターに従う」既定動作。
#[tauri::command]
fn set_overlay_monitor(
    app: tauri::AppHandle,
    store: tauri::State<ConfigStore>,
    monitor_id: Option<String>,
) -> Result<(), String> {
    match &monitor_id {
        Some(id) => {
            store
                .set("overlayMonitorId".to_string(), serde_json::json!(id))
                .map_err(|e| e.to_string())?;
        }
        None => {
            store
                .set("overlayMonitorId".to_string(), serde_json::Value::Null)
                .map_err(|e| e.to_string())?;
        }
    }
    if let Some(win) = app.get_webview_window("overlay") {
        let (monitor_pos, monitor_size) = resolve_overlay_monitor(&app, monitor_id.as_deref());
        let region = read_overlay_region(&store);
        let (pos, size) = apply_overlay_region(monitor_pos, monitor_size, region);
        win.set_position(tauri::Position::Physical(pos))
            .map_err(|e| e.to_string())?;
        win.set_size(tauri::Size::Physical(size))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 「モニターの一部の範囲だけに表示する」設定を保存し、既に開いている
/// オーバーレイウィンドウの位置・サイズもその場で更新する。x/y/width/height
/// は選んだモニターに対する割合(0.0〜1.0)。enabledがfalseの場合は範囲設定
/// 自体は保存しつつ(次にONにした時のために)、ウィンドウはモニター全体に戻す。
#[tauri::command]
fn set_overlay_region(
    app: tauri::AppHandle,
    store: tauri::State<ConfigStore>,
    enabled: bool,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    let spec = RegionSpec::clamped(x, y, width, height);
    store
        .set("overlayRegionEnabled".to_string(), serde_json::json!(enabled))
        .map_err(|e| e.to_string())?;
    store
        .set("overlayRegionX".to_string(), serde_json::json!(spec.x))
        .map_err(|e| e.to_string())?;
    store
        .set("overlayRegionY".to_string(), serde_json::json!(spec.y))
        .map_err(|e| e.to_string())?;
    store
        .set("overlayRegionWidth".to_string(), serde_json::json!(spec.width))
        .map_err(|e| e.to_string())?;
    store
        .set("overlayRegionHeight".to_string(), serde_json::json!(spec.height))
        .map_err(|e| e.to_string())?;

    if let Some(win) = app.get_webview_window("overlay") {
        let saved_monitor_id = store
            .get("overlayMonitorId")
            .and_then(|v| v.as_str().map(String::from));
        let (monitor_pos, monitor_size) = resolve_overlay_monitor(&app, saved_monitor_id.as_deref());
        let region = if enabled { Some(spec) } else { None };
        let (pos, size) = apply_overlay_region(monitor_pos, monitor_size, region);
        win.set_position(tauri::Position::Physical(pos))
            .map_err(|e| e.to_string())?;
        win.set_size(tauri::Size::Physical(size))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 「範囲指定」ボタン(control.js)用: 選択中のモニターいっぱいに、半透明の
/// 暗いスクリム(regionPicker.html)を張った専用ウィンドウを開く。ユーザーは
/// その上でマウスをドラッグして範囲を選び、離した瞬間にregion_picker.js側が
/// 直接set_overlay_regionを呼んで確定させ、自分でこのウィンドウを閉じる
/// (Rust側からは開くことだけを行い、確定・close自体はJS側に任せる設計。
/// 理由: この画面は選んだモニターの物理サイズそのままで開くため、JS側の
/// window.innerWidth/innerHeightがそのままモニターに対する絶対座標として
/// 使え、ドラッグ座標から%への変換をfrontendだけで完結できるため)。
///
/// 既に開いていた場合は前面に出すだけにする(多重に開かない)。
///
/// 重要: 致命的な不具合の修正。以前はこの関数が素の`fn`(非同期指定なし)
/// だったため、Tauriの仕組み上メインスレッド(イベントループのスレッド)上で
/// そのまま実行されていた。新しいウィンドウの作成(WebviewWindowBuilder::build())は
/// WebView2の初期化を伴う比較的重い処理で、内部的にイベントループがメッセージを
/// 処理し続けることを前提にしている可能性があり、メインスレッドをここで
/// 塞いでしまうと、ウィンドウ作成そのものが完了できずに固まってしまう
/// (実機で「ボタンを押しても選択画面が出てこない」「その後オーバーレイの
/// 表示も止まる」「再起動しても『(応答なし)』のまま固まる」という報告が
/// あった。タイトルバーに(応答なし)と出るのは、ウィンドウ自体はOSに
/// 認識されているのにメッセージループが処理されていない=典型的なメイン
/// スレッド固着の症状)。他のウィンドウ作成系コマンド
/// (viewer-app-tauri側のopen_bar_window等)と同じく#[tauri::command(async)]を
/// 付けて別スレッドで実行させることで解消する(ウィンドウの作成・操作自体は
/// Tauriが内部で常にメインスレッドへ処理を回すため、別スレッドから呼んでも
/// 安全)。
#[tauri::command(async)]
fn open_region_picker(app: tauri::AppHandle, store: tauri::State<ConfigStore>) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("regionPicker") {
        let _ = win.set_focus();
        return Ok(());
    }
    let saved_monitor_id = store
        .get("overlayMonitorId")
        .and_then(|v| v.as_str().map(String::from));
    let (monitor_pos, monitor_size) = resolve_overlay_monitor(&app, saved_monitor_id.as_deref());

    let win = WebviewWindowBuilder::new(
        &app,
        "regionPicker",
        WebviewUrl::App("region_picker.html".into()),
    )
    .additional_browser_args(WEBVIEW_ARGS)
    .title("ReaCast - 表示範囲を選択")
    .decorations(false)
    .transparent(true)
    .always_on_top(true)
    .skip_taskbar(true)
    .resizable(false)
    .shadow(false)
    .visible(true)
    .focused(true)
    .build()
    .map_err(|e| e.to_string())?;

    // 選んだモニターの外枠ぴったりに配置する。全体を覆う暗いスクリムなので、
    // 半透明(alpha≈90/255)の背景色を明示しておく(WebView2の透明ウィンドウは
    // 背景色を明示しないと環境依存の色になりうるため。他のウィンドウと同じ
    // 理由でここでも明示する)。
    win.set_background_color(Some(tauri::window::Color(8, 9, 12, 90)))
        .map_err(|e| e.to_string())?;
    win.set_position(tauri::Position::Physical(monitor_pos))
        .map_err(|e| e.to_string())?;
    win.set_size(tauri::Size::Physical(monitor_size))
        .map_err(|e| e.to_string())?;

    Ok(())
}

fn create_overlay_window(app: &tauri::AppHandle) -> tauri::Result<()> {
    if app.get_webview_window("overlay").is_some() {
        return Ok(());
    }

    // 設定で選んだモニターに合わせる(未設定なら主モニターいっぱいに広げる。
    // 取得できない場合は既定サイズにフォールバック)。「モニターの一部の範囲
    // だけに表示する」設定(overlayRegion*)が有効なら、そこからさらに絞り込む。
    let config_store = app.state::<ConfigStore>();
    let saved_monitor_id = config_store
        .get("overlayMonitorId")
        .and_then(|v| v.as_str().map(String::from));
    let (monitor_pos, monitor_size) = resolve_overlay_monitor(app, saved_monitor_id.as_deref());
    let region = read_overlay_region(&config_store);
    let (pos, size) = apply_overlay_region(monitor_pos, monitor_size, region);

    let win = WebviewWindowBuilder::new(app, "overlay", WebviewUrl::App("overlay.html".into()))
        .additional_browser_args(WEBVIEW_ARGS)
        .title("ReaCast overlay")
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .visible(true)
        // クリックを透過させるだけのオーバーレイなのでOS入力フォーカスは不要。
        // 初期フォーカスを持つと、配信中のゲーム画面側がフォーカスを失ってしまう
        // ことがあるため、フォーカスを与えないようにする
        .focused(false)
        .build()?;

    win.set_position(tauri::Position::Physical(pos))?;
    win.set_size(tauri::Size::Physical(size))?;
    // ゲーム画面の操作を邪魔しないよう、オーバーレイ自体はクリックを透過させる
    // (仕様書 v0.4 未確定事項: フルスクリーン排他モードのゲームとの相性はWindows実機での検証が必要)
    let _ = win.set_ignore_cursor_events(true);
    keep_off_taskbar(&win);

    // 「リアクションが他のウィンドウの裏に回って見えなくなる」という報告への対応。
    // .always_on_top(true)はウィンドウ作成時に一度「最前面グループ」に入れるだけで、
    // その後に他のアプリ(ゲーム、配信ソフトの別ウィンドウ、他の常時最前面系ツールなど)
    // が自分自身を最前面化すると、Windowsの仕様上そちらが最前面グループの中で
    // 後勝ちしてしまい、こちらのオーバーレイがその裏に回ってしまうことがある
    // (視聴者アプリのリアクションバー側では、追従処理のたびに最前面を取り直す
    // 保険が既に入っていたが、配信者アプリのオーバーレイ側には無かったため、
    // 同じ考え方で定期的に最前面を取り直す処理を追加する)。
    //
    // 通常時は2秒おき、リアクションが実際に飛んできてから数秒間はTopmostReasserter
    // (上部の定義・emit_overlay_reaction参照)により150ms間隔に切り替わる。
    // アニメーション再生中に「常に最前面」設定のゲーム側が自分を再主張してくる
    // 競争に負けにくくするための対策。
    // 2秒おきの通常時には、ついでにオーバーレイの位置・サイズのずれも直す
    // (realign_overlay_window参照。150ms間隔のバースト中はやらない)。
    // リアクション機能のOFF→ONでオーバーレイを作り直した時、前の画面のスレッドが
    // 2秒の待ちの間に新しい画面を見つけて動き続けないよう、作るたびに番号を進め、
    // 自分の番号でなくなったスレッドは終わる
    static OVERLAY_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let my_gen = OVERLAY_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let reassert_handle = app.clone();
    // タスクバーのボタンを消し直す時刻(keep_off_taskbar参照。30秒ごと)
    let mut taskbar_at = std::time::Instant::now();
    std::thread::spawn(move || loop {
        if OVERLAY_GEN.load(std::sync::atomic::Ordering::SeqCst) != my_gen {
            break;
        }
        let bursting = reassert_handle
            .try_state::<TopmostReasserter>()
            .map(|s| s.is_bursting())
            .unwrap_or(false);
        std::thread::sleep(if bursting {
            Duration::from_millis(150)
        } else {
            Duration::from_secs(2)
        });
        match reassert_handle.get_webview_window("overlay") {
            Some(win) => {
                if !bursting {
                    realign_overlay_window(&reassert_handle, &win);
                    sync_stage_size(&reassert_handle, &win);
                }
                reassert_topmost(&win);
                if !bursting && taskbar_at.elapsed() >= Duration::from_secs(30) {
                    taskbar_at = std::time::Instant::now();
                    keep_off_taskbar(&win);
                    for label in [DESKTOP_NICO_LABEL, desktop_label(false), desktop_label(true)] {
                        if let Some(w) = reassert_handle.get_webview_window(label) {
                            keep_off_taskbar(&w);
                        }
                    }
                }
                // デスクトップ字幕ウィンドウも同じ理由(スリープ明けのずれ・他の
                // 最前面ウィンドウに隠される)で、2秒おきに位置と最前面を直す
                if !bursting {
                    if let Some(nico) = reassert_handle.get_webview_window(DESKTOP_NICO_LABEL) {
                        let (pos, size) = nico_target_geometry(&reassert_handle);
                        if nico.outer_position().ok() != Some(pos) || nico.outer_size().ok() != Some(size) {
                            let _ = nico.set_position(tauri::Position::Physical(pos));
                            let _ = nico.set_size(tauri::Size::Physical(size));
                        }
                        if reassert_handle.state::<Arc<comments::CommentEngine>>().settings().desktop_topmost {
                            reassert_topmost(&nico);
                        }
                    }
                    for list in [false, true] {
                        if let Some(sub) = reassert_handle.get_webview_window(desktop_label(list)) {
                            realign_subtitle_window(&reassert_handle, &sub, list);
                            // 何かの拍子に隠れたままになっていたら出し直す
                            if matches!(sub.is_visible(), Ok(false)) {
                                let _ = sub.show();
                            }
                            // 「最前面に表示する」がOFFの時は前に出し直さない
                            if reassert_handle.state::<Arc<comments::CommentEngine>>().settings().desktop_topmost {
                                reassert_topmost(&sub);
                            }
                        }
                    }
                }
            }
            // オーバーレイウィンドウが無くなっている(アプリ終了中など)場合は
            // このスレッドも静かに終了する。
            None => break,
        }
    });

    Ok(())
}

fn create_control_window(app: &tauri::AppHandle) -> tauri::Result<()> {
    if app.get_webview_window("control").is_some() {
        return Ok(());
    }
    let (w, h) = window_size::saved(app, "control", (720.0, 700.0), (300.0, 200.0));
    let win = WebviewWindowBuilder::new(app, "control", WebviewUrl::App("control.html".into()))
        .additional_browser_args(WEBVIEW_ARGS)
        .title("ReaCast - コントロールパネル")
        // 左にタブがあるので、中身が今までと同じ幅(560px)で見えるように横を広げてある。
        // 縦に収まらない時は、タブの中身(control.htmlのmain)だけがスクロールする
        // 大きさを変えた人は、次もその大きさで開く(window_size.rs)
        .inner_size(w, h)
        .build()?;
    window_size::track(&win);

    // コントロールパネルを×で閉じても、裏で常時起動している透明な全画面の
    // オーバーレイウィンドウが残ったままだと、Tauriは「全ウィンドウが閉じたら終了」
    // なのでアプリ全体が終了せず、タスクマネージャーで強制終了しないと落とせない
    // 状態になっていた。コントロールパネルを閉じたらアプリ全体を終了するようにする。
    let app_handle = app.clone();
    // 最小化した際は、タスクバーに最小化アイコンとして残す代わりにウィンドウ
    // ごと隠す(=タスクトレイのアイコンだけが残る状態にする)。配信中は
    // コントロールパネルを閉じずに(オーバーレイ・配信自体は継続したまま)
    // 邪魔にならないよう隠しておきたい、という要望への対応。
    // 詳しい理由はviewer-app-tauri/src-tauri/src/lib.rsのcreate_main_window
    // 内の同種のコメントを参照(Resizedイベントを使う回りくどい理由も同じ)。
    let win_for_minimize = win.clone();
    win.on_window_event(move |event| match event {
        tauri::WindowEvent::CloseRequested { .. } => {
            app_handle.exit(0);
        }
        tauri::WindowEvent::Resized(_) => {
            if win_for_minimize.is_minimized().unwrap_or(false) {
                let _ = win_for_minimize.hide();
            }
        }
        _ => {}
    });

    Ok(())
}

#[derive(serde::Serialize)]
struct Credentials {
    #[serde(rename = "roomId")]
    room_id: String,
    #[serde(rename = "broadcasterToken")]
    broadcaster_token: String,
}

#[derive(serde::Serialize)]
struct RelayAddress {
    host: String,
    port: u16,
}

#[derive(serde::Serialize)]
struct OverlaySettings {
    #[serde(rename = "glyphScale")]
    glyph_scale: f64,
    #[serde(rename = "glyphOpacity")]
    glyph_opacity: f64,
    #[serde(rename = "comboGrowthEnabled")]
    combo_growth_enabled: bool,
    // 「このリアクションは連打しても大きくしない」を個別に指定できる
    // リアクションIDの一覧(未設定=空配列=従来通り全リアクションが対象)。
    // comboGrowthEnabled(全体ON/OFF)とは別軸で、こちらは「全体はONのまま、
    // 特定のリアクションだけ除外したい」という要望への対応。
    #[serde(rename = "noComboGrowthIds")]
    no_combo_growth_ids: Vec<String>,
}

/// ConfigStoreから「絵文字の大きさ」を読む。未設定(初回起動時など)は
/// 既定の1.0(=100%)を返す。壊れた値(0以下やNaNなど)が入っていた場合も
/// 安全側の既定値にフォールバックする。
fn read_glyph_scale(store: &ConfigStore) -> f64 {
    store
        .get("glyphScale")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0)
}

/// ConfigStoreから「スタンプの透明度」を読む。未設定時は既定の1.0(=不透明)。
fn read_glyph_opacity(store: &ConfigStore) -> f64 {
    store
        .get("glyphOpacity")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0)
}

/// ConfigStoreから「連打で大きくなる」設定を読む。未設定時は既定でON
/// (従来通りの挙動)。
fn read_combo_growth_enabled(store: &ConfigStore) -> bool {
    store
        .get("comboGrowthEnabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// ConfigStoreから「大きくしない」に個別指定されているリアクションIDの一覧を
/// 読む。未設定時・壊れた値の場合は空配列(=デフォルトで全リアクションが
/// チェック済み=従来通り大きくなる、という要望どおりの既定挙動)。
fn read_no_combo_growth_ids(store: &ConfigStore) -> Vec<String> {
    store
        .get("noComboGrowthIds")
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[tauri::command]
fn get_credentials(store: tauri::State<ConfigStore>) -> Credentials {
    Credentials {
        room_id: store
            .get("roomId")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default(),
        broadcaster_token: store
            .get("broadcasterToken")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default(),
    }
}

#[tauri::command]
fn get_relay_address() -> RelayAddress {
    RelayAddress {
        host: default_relay_host(),
        port: default_relay_port(),
    }
}

#[tauri::command]
fn get_overlay_settings(store: tauri::State<ConfigStore>) -> OverlaySettings {
    OverlaySettings {
        glyph_scale: read_glyph_scale(&store),
        glyph_opacity: read_glyph_opacity(&store),
        combo_growth_enabled: read_combo_growth_enabled(&store),
        no_combo_growth_ids: read_no_combo_growth_ids(&store),
    }
}

/// 設定パネルの「絵文字の大きさ」スライダーから呼ばれる。値を保存した上で、
/// 今開いているTauriのオーバーレイウィンドウとOBS側の両方に即座に反映する
/// (どちらもウィンドウ/ブラウザソースを開き直さなくてもその場で変わる)。
#[tauri::command]
fn set_overlay_glyph_scale(
    app: tauri::AppHandle,
    store: tauri::State<ConfigStore>,
    obs_bridge: tauri::State<obs_bridge::ObsBridge>,
    scale: f64,
) -> Result<(), String> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err("scaleは正の数で指定してください".to_string());
    }
    // 極端な値で表示が壊れないよう範囲を絞る(overlay.js側のapplyGlyphScaleの
    // クランプ範囲と合わせてある)。
    let clamped = scale.clamp(0.3, 3.0);
    store
        .set("glyphScale".to_string(), serde_json::json!(clamped))
        .map_err(|e| e.to_string())?;
    if let Some(win) = app.get_webview_window("overlay") {
        win.emit(
            "overlay:settings",
            serde_json::json!({ "glyphScale": clamped }),
        )
        .map_err(|e| e.to_string())?;
    }
    obs_bridge.set_glyph_scale(clamped);
    Ok(())
}

/// 設定パネルの「スタンプの透明度」スライダーから呼ばれる。set_overlay_glyph_scale
/// と同じ構造(保存→Tauriオーバーレイへemit→OBS側へも反映)。
#[tauri::command]
fn set_overlay_glyph_opacity(
    app: tauri::AppHandle,
    store: tauri::State<ConfigStore>,
    obs_bridge: tauri::State<obs_bridge::ObsBridge>,
    opacity: f64,
) -> Result<(), String> {
    if !opacity.is_finite() || opacity <= 0.0 {
        return Err("opacityは正の数で指定してください".to_string());
    }
    // 0(完全に見えない)は事実上「表示しない」と同じで意味が無く、誤操作で
    // そこまで下げてしまうと「リアクションが届いているのに何も見えない」と
    // 誤解される恐れがあるため、下限を0.1(10%)に絞っておく。
    let clamped = opacity.clamp(0.1, 1.0);
    store
        .set("glyphOpacity".to_string(), serde_json::json!(clamped))
        .map_err(|e| e.to_string())?;
    if let Some(win) = app.get_webview_window("overlay") {
        win.emit(
            "overlay:settings",
            serde_json::json!({ "glyphOpacity": clamped }),
        )
        .map_err(|e| e.to_string())?;
    }
    obs_bridge.set_glyph_opacity(clamped);
    Ok(())
}

/// 設定パネルの「連打すると大きくなる」チェックボックスから呼ばれる。
#[tauri::command]
fn set_overlay_combo_growth(
    app: tauri::AppHandle,
    store: tauri::State<ConfigStore>,
    obs_bridge: tauri::State<obs_bridge::ObsBridge>,
    enabled: bool,
) -> Result<(), String> {
    store
        .set("comboGrowthEnabled".to_string(), serde_json::json!(enabled))
        .map_err(|e| e.to_string())?;
    if let Some(win) = app.get_webview_window("overlay") {
        win.emit(
            "overlay:settings",
            serde_json::json!({ "comboGrowthEnabled": enabled }),
        )
        .map_err(|e| e.to_string())?;
    }
    obs_bridge.set_combo_growth_enabled(enabled);
    Ok(())
}

/// 設定パネルの「個別リアクションごとの『大きくしない』チップ一覧」から
/// 呼ばれる。set_overlay_combo_growthと同じ構造(保存→Tauriオーバーレイへ
/// emit→OBS側へも反映)だが、こちらは全体ON/OFFではなくIDの配列を丸ごと
/// 置き換える形にしてある(チップ側の実装をシンプルにするため。差分計算は
/// せず、チェックが変わるたびに毎回「今チェックが外れているID全部」を
/// 送り直す)。
#[tauri::command]
fn set_overlay_no_combo_growth_ids(
    app: tauri::AppHandle,
    store: tauri::State<ConfigStore>,
    obs_bridge: tauri::State<obs_bridge::ObsBridge>,
    ids: Vec<String>,
) -> Result<(), String> {
    store
        .set("noComboGrowthIds".to_string(), serde_json::json!(ids))
        .map_err(|e| e.to_string())?;
    if let Some(win) = app.get_webview_window("overlay") {
        win.emit(
            "overlay:settings",
            serde_json::json!({ "noComboGrowthIds": ids.clone() }),
        )
        .map_err(|e| e.to_string())?;
    }
    obs_bridge.set_no_combo_growth_ids(ids);
    Ok(())
}

/// どの窓のWebView2にも同じものを渡す(窓ごとに違うと、後から開く窓が作れない)。
/// 前半はTauriが既定で渡しているもの。ThrottleMainFrameTo60Hzは、リフレッシュレートの高い
/// モニター(180Hzなど)でも描き直しを60Hzくらい(180Hzなら90回/秒)までにする。リアクションの
/// 表示中、2560x1440の画面全体を毎秒180回描いていて、ゲーム中などに重かった(2026-10-30)
pub(crate) const WEBVIEW_ARGS: &str =
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --enable-features=ThrottleMainFrameTo60Hz";

/// オーバーレイ(overlay.js)が、自分の窓の大きさを伝えてくる。OBSのブラウザソースは
/// この大きさで動かして縮めて映す(位置・当たり判定を自分の画面と同じにするため)
#[tauri::command]
fn set_overlay_stage_size(obs_bridge: tauri::State<obs_bridge::ObsBridge>, w: f64, h: f64) {
    if w.is_finite() && h.is_finite() && w >= 100.0 && h >= 100.0 && w <= 20000.0 && h <= 20000.0 {
        obs_bridge.set_stage_size(w, h);
    }
}

/// 設定パネルに出す、OBSのブラウザソースのおすすめの大きさの元(オーバーレイの窓の大きさ)
#[tauri::command]
fn get_overlay_stage_size(obs_bridge: tauri::State<obs_bridge::ObsBridge>) -> serde_json::Value {
    let (w, h) = obs_bridge.stage_size();
    serde_json::json!({ "w": w, "h": h })
}

// 視聴者アプリ(viewer-app-tauri)側で見つかった不具合と同種の予防策として、
// こちらもcfg_get/cfg_setを非同期化しておく。ConfigStore::set()は呼ばれる
// たびに設定ファイル全体を同期的にディスクへ書き込む実装で、素の`fn`の
// ままだとメインスレッド(イベントループ)上で実行されてしまう。配信者アプリ
// では現状これらを高頻度に呼ぶポーリング処理は無いため実害は出ていなかったが、
// 今後の変更で頻度が上がっても同じ問題(操作への反応が遅れる・終了が
// もたつく)が再発しないよう、揃って非同期実行に変更しておく。
#[tauri::command(async)]
fn cfg_get(store: tauri::State<ConfigStore>, key: String) -> Option<serde_json::Value> {
    store.get(&key)
}

#[tauri::command(async)]
fn cfg_set(
    store: tauri::State<ConfigStore>,
    key: String,
    value: serde_json::Value,
) -> Result<(), String> {
    store.set(key, value).map_err(|e| e.to_string())
}

/// 中継サーバーから届いた(または動作確認用にコントロールパネルから送った)
/// リアクションを、オーバーレイウィンドウに転送する。
/// リアクション機能を使うか(コントロールパネルの「リアクション機能を使う」。既定はON)。
/// OFFの間はオーバーレイの画面を作らず、中継サーバーにも繋がない(control.js)。
fn reactions_enabled(store: &ConfigStore) -> bool {
    store.get("reactionsEnabled").and_then(|v| v.as_bool()).unwrap_or(true)
}

/// リアクション機能のON/OFFを切り替える。OFFにするとオーバーレイの画面を閉じる
/// (最前面の取り直しのスレッドも、画面が無くなると止まる)。ONにすると作り直す。
#[tauri::command(async)]
fn set_reactions_enabled(app: tauri::AppHandle, store: tauri::State<ConfigStore>, enabled: bool) -> Result<(), String> {
    store
        .set("reactionsEnabled".into(), serde_json::Value::Bool(enabled))
        .map_err(|e| e.to_string())?;
    match (enabled, app.get_webview_window("overlay")) {
        (false, Some(win)) => win.destroy().map_err(|e| e.to_string())?,
        (true, None) => create_overlay_window(&app).map_err(|e| e.to_string())?,
        _ => {}
    }
    log::info!("リアクション機能を{}", if enabled { "ON" } else { "OFF" });
    // コントロールパネルとコメント設定の「かんたん設定」の両方から切り替えられるので、
    // もう一方のチェックも合わせる
    let _ = app.emit("reactions:enabled", enabled);
    Ok(())
}

#[tauri::command]
fn emit_overlay_reaction(app: tauri::AppHandle, emoji: String, viewer_id: Option<String>) -> Result<(), String> {
    show_reaction(&app, &emoji, &viewer_id.unwrap_or_default())
}

/// リアクションをオーバーレイとOBSに表示する(視聴者からのもの・テスト送信・
/// コメントとの連動のどれもここを通る)。配信者がOFFにしたリアクションは出さない。
pub(crate) fn show_reaction(app: &tauri::AppHandle, emoji: &str, viewer_id: &str) -> Result<(), String> {
    let store = app.state::<ConfigStore>();
    if !reactions_enabled(&store) {
        return Ok(());
    }
    // 視聴者からのリアクション・テスト送信はcontrol.js側で確認済み。コメントとの連動は
    // ここで確認する(OFFにしたものが連動で出てしまわないように)
    if viewer_id == "comment" || viewer_id == "voice" {
        let disabled = store.get("disabledReactionIds").and_then(|v| v.as_array().cloned()).unwrap_or_default();
        if disabled.iter().any(|v| v.as_str() == Some(emoji)) {
            return Ok(());
        }
        // 統計(ONの時だけ)。視聴者からのリアクションはcontrol.jsが間引く前に数える
        app.state::<stats::Stats>().linked_reaction(app, emoji);
    }
    // 「自分の画面には表示しない(OBS経由の配信画面にのみ表示)」設定。ONの間は
    // Tauri本体のオーバーレイウィンドウへの反映(=配信者自身のモニターに映る分)
    // だけを省略する。OBSの「ブラウザ」ソース向けの配信(下のobs_bridge呼び出し)は
    // この設定に関わらず常に行うため、視聴者が見る配信画面には通常通り表示される。
    // 話した言葉で飛んだリアクションには印を付ける(設定でOFFにできる)
    let voice_mark = viewer_id == "voice"
        && app
            .try_state::<std::sync::Arc<comments::CommentEngine>>()
            .map(|e| e.settings().voice_reaction_mark)
            .unwrap_or(true);
    // 🍄の効果のように、ランダムで決まるものを自分の画面とOBSで同じにするための種
    let seed = reaction_seed();
    // 自分の画面とOBSに届くまでの時間が少し違うので、どちらも「この時刻」に表示する(ミリ秒)
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
        + REACTION_LEAD_MS;
    let hide_local = store
        .get("hideLocalOverlay")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !hide_local {
        if let Some(win) = app.get_webview_window("overlay") {
            // リアクションが実際に表示される瞬間に合わせて最前面を取り直しておく
            // (2秒おきの定期的な取り直し(create_overlay_window参照)だけだと、
            // ちょうど裏に回っている数秒の間にリアクションが飛んできて見逃されて
            // しまう可能性があるため、表示のたびにも念のため取り直す)。
            reassert_topmost(&win);
            // アニメーション自体は最長でも5秒程度で終わる(overlay.jsのanimationDurationMs
            // 参照)。この間はTopmostReasserterのバーストモードに入り、150ms間隔で
            // 最前面を取り直し続けることで、アニメーション再生中に「常に最前面」設定の
            // ゲーム側へ裏返されてしまう確率を下げる。
            app.state::<TopmostReasserter>().bump(Duration::from_millis(5000));
            win.emit(
                "overlay:reaction",
                serde_json::json!({ "emoji": emoji, "viewerId": viewer_id, "mark": voice_mark, "seed": seed, "at": at }),
            )
            .map_err(|e| e.to_string())?;
        }
    }
    // OBSの「ブラウザ」ソースが繋がっていれば、そちらにも同じリアクションを配信する
    // (obs_bridge.rs参照。誰も繋いでいなくても問題なく無視される)。
    app.state::<obs_bridge::ObsBridge>()
        .broadcast_reaction(&emoji, &viewer_id, voice_mark, seed, at);
    Ok(())
}

/// リアクションを表示するまでの待ち(自分の画面とOBSで、届くのがずれても同時に出すため)
const REACTION_LEAD_MS: u64 = 250;

/// リアクション1回ごとの乱数の種(overlay.jsのseededRandom。32ビット)
fn reaction_seed() -> u32 {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let x = (t ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (x >> 32) as u32
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // コメント機能の「参照」ボタン(読み上げソフト・アイコンのフォルダを選ぶ)用
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // 多重起動防止。2回目の起動を検知したら、既存のコントロールパネルを
            // 前面に出すだけにする(オーバーレイ・接続が重複するのを防ぐ)。
            #[cfg(desktop)]
            app.handle().plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
                if let Some(w) = app.get_webview_window("control") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }))?;

            // 不具合調査用のログファイル(配布版でも書く。applog.rs参照)
            app.handle().plugin(applog::plugin())?;
            applog::install_panic_hook();
            applog::log_startup();

            let app_data_dir = app.path().app_data_dir()?;
            let config_path = app_data_dir.join("broadcaster-config.json");
            let store = ConfigStore::load(config_path);
            applog::apply_saved_level(&store);

            // 初回起動時のみ部屋の認証情報を生成し、以後は同じものを使い続ける
            // (配信者が一度伝えた合言葉がずっと有効であるようにするため)
            let has_credentials =
                store.get("roomId").is_some() && store.get("broadcasterToken").is_some();
            if !has_credentials {
                let (room_id, broadcaster_token) = connect_code::generate_room_credentials();
                store
                    .set("roomId".into(), serde_json::json!(room_id))
                    .ok();
                store
                    .set(
                        "broadcasterToken".into(),
                        serde_json::json!(broadcaster_token),
                    )
                    .ok();
            }
            // 合言葉も初回起動時に適当な初期値を用意しておく(配信者は設定
            // パネルからいつでも好きな文字列に変更できる)。
            if store.get("passphrase").is_none() {
                store
                    .set(
                        "passphrase".into(),
                        serde_json::json!(connect_code::generate_default_passphrase()),
                    )
                    .ok();
            }

            let initial_glyph_scale = read_glyph_scale(&store);
            let initial_glyph_opacity = read_glyph_opacity(&store);
            let initial_combo_growth_enabled = read_combo_growth_enabled(&store);
            let initial_no_combo_growth_ids = read_no_combo_growth_ids(&store);
            app.manage(store);
            app.manage(obs_bridge::start(
                initial_glyph_scale,
                initial_glyph_opacity,
                initial_combo_growth_enabled,
                initial_no_combo_growth_ids,
            ));
            image_check::init(app.handle());
            // create_overlay_window内で立ち上げる最前面取り直しスレッドが参照する
            // ため、ウィンドウを作る前に必ず管理下に置いておく。
            app.manage(TopmostReasserter::new());
            app.manage(stats::Stats::default());
            stats::start_flusher(app.handle().clone());

            // コメント読み上げ・字幕機能。設定を読み込み、見た目の設定をOBS向けの
            // 画面に配っておく(取得自体は「開始」を押すか、起動時に自動開始が
            // ONの場合だけ始まる)。
            let comment_settings = comments::load_settings(&app.state::<ConfigStore>());
            let engine = comments::CommentEngine::new(app.handle().clone(), comment_settings.clone());
            engine.apply_settings(comment_settings.clone());
            app.manage(engine.clone());
            engine.start_history_keeper();
            if let Err(e) = comments::hotkeys::apply(app.handle(), &comment_settings) {
                log::warn!("{e}");
            }
            // 自分の声の字幕: 音声認識の画面からのメッセージを受け取り、ONならEdgeの窓を開く
            app.manage(voice::VoiceManager::default());
            voice::start_listener(app.handle().clone());
            voice::restore_muted(app.handle());
            voice::sync(app.handle());
            local_translate::sync(app.handle());
            emoji_font::init(app.handle());
            addons::init(app.handle());
            if comment_settings.start_on_launch
                && !(comment_settings.thread_url.trim().is_empty() && comment_settings.sub_thread_url.trim().is_empty())
            {
                if engine.start(&comment_settings.thread_url).is_ok() {
                    let h = app.handle().clone();
                    // setup()はメインスレッドで動くので、字幕ウィンドウの作成は別スレッドから。
                    // 起動の途中(アプリの準備が終わる前)に作ると、字幕の窓が見えないまま
                    // になることがあった(PCの再起動直後・自動アップデートの再起動直後に
                    // 報告あり。チェックを入れ直すと直った)ので、少し待ってから作る
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(2500));
                        sync_subtitle_window(&h);
                    });
                }
            }

            let handle = app.handle().clone();
            if reactions_enabled(&app.state::<ConfigStore>()) {
                create_overlay_window(&handle)?;
            }
            create_control_window(&handle)?;

            // タスクトレイに常駐アイコンを出す。コントロールパネルを最小化すると
            // ウィンドウごと隠れる(create_control_window参照)ため、再度開く・
            // 終了するための手段としてこのアイコンが唯一の入口になる
            // (viewer-app-tauri/src-tauri/src/lib.rsの同種の実装を踏襲)。
            let open_item =
                MenuItem::with_id(&handle, "open", "コントロールパネルを開く", true, None::<&str>)?;
            let comments_item = MenuItem::with_id(
                &handle,
                "comments",
                "コメント読み上げ・字幕の設定を開く",
                true,
                None::<&str>,
            )?;
            let minimize_item = MenuItem::with_id(
                &handle,
                "minimize",
                "コントロールパネルを隠す",
                true,
                None::<&str>,
            )?;
            let quit_item = MenuItem::with_id(
                &handle,
                "quit",
                "終了(配信の受信・オーバーレイ表示も終了します)",
                true,
                None::<&str>,
            )?;

            let tray_menu =
                Menu::with_items(&handle, &[&open_item, &comments_item, &minimize_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::new()
                .menu(&tray_menu)
                // 重要: tray-iconクレートは既定でmenu_on_left_click=trueになっており、
                // 左クリックでもOS標準のメニューが自動的に開いてしまう。下記の
                // on_tray_icon_eventで「左クリックでウィンドウを復元する」独自の
                // 処理も別途行っているため、両方が同時に発火すると、メニューが
                // 開いた直後にウィンドウがフォーカスを奪ってメニューを閉じてしまい、
                // 「一瞬何か出てきてすぐ閉じる」ように見えるバグの原因になっていた
                // (viewer-app-tauri側の同種の実装・コメントも参照)。左クリックでの
                // メニュー表示自体を無効化する。
                .show_menu_on_left_click(false)
                .tooltip("ReaCast(起動中)\n左クリックでコントロールパネルを表示します\n右クリックでメニューを表示します")
                .on_menu_event(move |app, event| {
                    let id = event.id.as_ref();
                    match id {
                        "quit" => {
                            app.exit(0);
                        }
                        "comments" => {
                            let app = app.clone();
                            std::thread::spawn(move || {
                                let _ = open_comment_settings_window(&app, false);
                            });
                        }
                        "minimize" => {
                            if let Some(w) = app.get_webview_window("control") {
                                let _ = w.hide();
                            }
                        }
                        "open" => {
                            if let Some(w) = app.get_webview_window("control") {
                                let _ = w.unminimize();
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("control") {
                            let _ = w.unminimize();
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                });
            if let Some(icon) = handle.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
            // トレイアイコンはあくまで補助機能なので、環境によって作成に失敗しても
            // (例: デスクトップ環境にトレイが無い等)アプリ本体は起動を続ける。
            if let Err(e) = tray_builder.build(&handle) {
                log::warn!("tray icon creation failed (continuing without it): {e}");
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            image_check::image_check_state,
            image_check::image_check_decide,
            image_check::image_check_bytes,
            get_credentials,
            get_relay_address,
            get_overlay_settings,
            set_overlay_stage_size,
            get_overlay_stage_size,
            set_overlay_glyph_scale,
            set_overlay_glyph_opacity,
            set_overlay_combo_growth,
            set_overlay_no_combo_growth_ids,
            cfg_get,
            cfg_set,
            emit_overlay_reaction,
            set_reactions_enabled,
            list_monitors,
            set_overlay_monitor,
            set_overlay_region,
            open_region_picker,
            updater::check_for_update,
            updater::get_app_version,
            updater::get_changelog,
            window_size::window_layout_reset,
            applog::log_from_frontend,
            applog::get_log_level,
            applog::set_log_level,
            applog::open_log_dir,
            support_thread::open_support_thread,
            updater::download_and_apply_update,
            open_comment_settings,
            comments::comments_get_settings,
            comments::comments_save_settings,
            comments::comments_status,
            comments::comments_audience,
            addons::addons_list,
            addons::addons_set_enabled,
            addons::addons_set_safe_mode,
            addons::addons_reload,
            addons::addons_tts_presets,
            addons::addons_open_folder,
            comments::comments_start,
            comments::comments_stop,
            comments::comments_test,
            comments::comments_test_list,
            comments::comments_check_youtube,
            comments::comments_check_twitch,
            comments::comments_check_niconico,
            comments::comments_check_twitcasting,
            comments::comments_list_threads,
            comments::comments_switch_thread,
            comments::comments_post,
            comments::comments_view_thread,
            comments::comments_skip,
            preflight::preflight_check,
            voice::voice_status,
            voice::voice_reopen,
            voice::voice_edge_usage,
            voice::voice_toggle_mute,
            local_translate::translate_status,
            emoji_font::emoji_font_status,
            emoji_font::emoji_font_download,
            emoji_font::emoji_font_remove,
            emoji_font::emoji_font_set_all,
            local_translate::translate_show_window,
            tts::tts_list_speakers,
            tts::tts_list_devices,
            tts::tts_test,
            tts::tts_find_exe,
            backup::export_settings,
            backup::import_settings,
            comments::comments_default_reaction_rules,
            comments::comments_preview_draft,
            comments::comments_first_post_template,
            comments::comments_toggle_pause,
            comments::comments_suspend_hotkeys,
            comments::comments_hotkey_from_page,
            comments::comments_reset_settings,
            fonts::list_system_fonts,
            comments::comments_apply_hotkeys,
            comments::comments_get_thread,
            comments::comments_replay,
            comments::comments_replay_res,
            comments::comments_add_setting_line,
            comments::comments_list_interactive,
            comments::comments_list_collapse,
            comments::comments_clear_list,
            comments::comments_desktop_moved,
            comments::comments_read_from,
            comments::comments_search_web,
            comments::comments_open_obs_guide,
            comments::comments_open_addon_guide,
            comments::comments_open_tts_download,
            comments::comments_default_settings,
            comments::comments_desktop_adjusting,
            comments::comments_desktop_adjust,
            comments::comments_desktop_reset,
            comments::comments_pick_exe,
            comments::comments_pick_folder,
            comments::comments_pick_sound,
            comments::comments_test_chime,
            comments::comments_save_preset_file,
            comments::comments_open_preset_file,
            stats::stats_viewer_reaction,
            stats::stats_list,
            stats::stats_get,
            stats::stats_delete,
            open_stats_window,
            obs_set_poll,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, event| {
            // 終了する時に、自分の声の字幕のために開いたEdgeも閉じる
            if let tauri::RunEvent::Exit = event {
                voice::stop(app);
                local_translate::stop();
                // 統計のまだ保存していない分(最大30秒ぶん)を保存する
                app.state::<stats::Stats>().flush(app);
            }
        });
}
