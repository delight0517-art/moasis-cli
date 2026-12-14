use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    extract_json_string_field, extract_json_u64_field, json_escape, restrict_dir_permissions,
    extract_json_bool_field, extract_json_object_slice, extract_nested_json_string_field,
    http_request, user_home_dir,
};

fn state_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("MOASIS_KMONG_ANDROID_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    user_home_dir().join(".moasis").join("kmong-android")
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if ch == ' ' {
            out.push('-');
        }
    }
    if out.is_empty() {
        "default".to_string()
    } else {
        out
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn load_state(app: &str) -> Option<String> {
    let slug = sanitize_slug(app);
    let path = state_dir().join(format!("{slug}.json"));
    fs::read_to_string(path).ok()
}

const INBOX_PREFIX: &str = "https://kmong.com/inboxes?";
const ASIDE_RESULT_PREFIX: &str = "MOASIS_KMONG_RESULT ";

fn numeric_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn exact_inbox_url(state: &str, order_id: &str) -> Result<String, String> {
    if !numeric_id(order_id)
        || extract_json_string_field(state, "order_id").as_deref() != Some(order_id)
    {
        return Err("KMONG_ORDER_MISMATCH: supply the exact saved order ID".into());
    }
    let url = extract_json_string_field(state, "seller_url")
        .ok_or("KMONG_INBOX_UNBOUND: save the order's exact inbox link")?;
    let query = url.strip_prefix(INBOX_PREFIX)
        .ok_or("KMONG_INBOX_INVALID: expected the official Kmong inbox URL")?;
    let mut group = None;
    let mut partner = None;
    for param in query.split('&') {
        let (name, value) = param.split_once('=')
            .ok_or("KMONG_INBOX_INVALID: invalid inbox query")?;
        match name {
            "inbox_group_id" if group.is_none() && numeric_id(value) => group = Some(value),
            "partner_id" if partner.is_none() && numeric_id(value) => partner = Some(value),
            _ => return Err("KMONG_INBOX_INVALID: expected one group ID and one partner ID".into()),
        }
    }
    let (Some(group), Some(partner)) = (group, partner) else {
        return Err("KMONG_INBOX_INVALID: missing group or partner ID".into());
    };
    Ok(format!("{INBOX_PREFIX}inbox_group_id={group}&partner_id={partner}"))
}

fn parse_aside_result(output: &str, order_id: &str, expected_url: &str) -> Result<String, String> {
    let run = extract_json_object_slice(output, "run")
        .ok_or("ASIDE_UNAVAILABLE: no browser REPL response; check the configured local profile")?;
    if extract_json_string_field(run, "error").is_some() {
        return Err("ASIDE_REPL_FAILED: the local browser could not execute the inbox check".into());
    }
    let console = extract_nested_json_string_field(run, "text").unwrap_or_default();
    let receipt = console.lines()
        .find_map(|line| line.strip_prefix(ASIDE_RESULT_PREFIX))
        .ok_or("ASIDE_NO_READBACK: the browser returned no inbox evidence")?;
    let code = extract_json_string_field(receipt, "status").unwrap_or_default();
    match code.as_str() {
        "wrong_room" => Err("KMONG_INBOX_REDIRECTED: the browser did not land on the saved conversation".into()),
        "transcript_unavailable" => Err("KMONG_TRANSCRIPT_UNAVAILABLE: the exact inbox loaded without a verified visible message region".into()),
        "login_required" if extract_json_bool_field(receipt, "ok") == Some(false) => Ok(format!(
            r#"{{"ok":false,"status":"login_required","order_id":{},"url":{}}}"#,
            json_escape(order_id),
            json_escape(&extract_json_string_field(receipt, "current_url").unwrap_or_default()),
        )),
        "ok" if extract_json_bool_field(receipt, "ok") == Some(true)
            && extract_json_string_field(receipt, "url").as_deref() == Some(expected_url) => {
            let transcript = extract_json_string_field(receipt, "transcript")
                .filter(|body| !body.trim().is_empty())
                .ok_or("KMONG_TRANSCRIPT_UNAVAILABLE: the message region is empty")?;
            Ok(format!(
                r#"{{"ok":true,"order_id":{},"url":{},"visible_transcript":{}}}"#,
                json_escape(order_id), json_escape(expected_url), json_escape(&transcript),
            ))
        }
        _ => Err("ASIDE_NO_READBACK: invalid inbox evidence".into()),
    }
}

const POLICY_UNAVAILABLE: &str = "FOCUS_FENCE_POLICY_UNAVAILABLE: M-Oasis could not verify the active Focus Fence policy. Use this MCP again after its policy connection returns.";

fn authorize_inbox(api_host: &str, api_port: u16, url: &str) -> Result<(), String> {
    if !matches!(api_host, "127.0.0.1" | "localhost" | "::1") {
        return Err(POLICY_UNAVAILABLE.into());
    }
    let payload = format!(r#"{{"url":{}}}"#, json_escape(url));
    let response = http_request(api_host, api_port, "POST", "/api/browser/authorize", Some(&payload), 5)
        .map_err(|error| format!(
            "FOCUS_FENCE_POLICY_UNAVAILABLE: M-Oasis policy endpoint {api_host}:{api_port} is unavailable ({error}). Keep browser access stopped until the service returns."
        ))?;
    match (response.status, extract_json_bool_field(&response.body, "allowed")) {
        (200, Some(true)) if extract_json_string_field(&response.body, "url").as_deref() == Some(url) => Ok(()),
        (403, _) | (200, Some(false)) => Err("FOCUS_FENCE_BLOCKED: M-Oasis stopped before browser access because Focus Fence denied the exact inbox.".into()),
        _ => Err(POLICY_UNAVAILABLE.into()),
    }
}

fn run_inbox(app: &str, order_id: &str, api_host: &str, api_port: u16, keep_login_tab: bool) -> Result<String, String> {
    let saved = load_state(app).ok_or("KMONG_INBOX_UNBOUND: no saved Kmong state for this app")?;
    let url = exact_inbox_url(&saved, order_id)?;
    authorize_inbox(api_host, api_port, &url)?;
    let install = user_home_dir().join(".local/lib/moasis-aside");
    let cli = install.join("Aside CLI.app/Contents/MacOS/aside");
    if !cli.is_file() {
        return Err("ASIDE_NOT_INSTALLED: the official Aside CLI is missing from the M-Oasis integration directory".into());
    }
    let profile = fs::read_to_string(install.join("profile-id"))
        .map_err(|_| "ASIDE_PROFILE_UNBOUND: configure an existing local Aside profile once")?;
    let profile = profile.trim();
    if profile.is_empty() || !profile.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
        return Err("ASIDE_PROFILE_INVALID: the saved profile ID is invalid".into());
    }

    let script = format!(
        "const expectedInbox = {};\nconst keepLoginTab = {};\n{}",
        json_escape(&url),
        if keep_login_tab { "true" } else { "false" },
        include_str!("kmong_inbox.js"),
    );
    let output = Command::new(cli)
        .args(["repl", "--host", "local", "--profile", profile, "--agent", "chatgpt",
            "--title", "M-Oasis Kmong inbox", "--json", &script])
        .output()
        .map_err(|_| "ASIDE_UNAVAILABLE: the official local CLI could not start")?;
    if output.stdout.is_empty() {
        return Err("ASIDE_UNAVAILABLE: check that the saved local browser profile is connected".into());
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| "ASIDE_NO_READBACK: the browser returned invalid text")?;
    parse_aside_result(stdout, order_id, &url)
}

pub fn read_inbox(app: &str, order_id: &str, api_host: &str, api_port: u16) -> Result<String, String> {
    let result = run_inbox(app, order_id, api_host, api_port, false)?;
    if extract_json_string_field(&result, "status").as_deref() == Some("login_required") {
        return Err("KMONG_LOGIN_REQUIRED: use moasis_kmong_android_open_login to keep the exact order's sign-in screen available".into());
    }
    Ok(result)
}

pub fn open_login(app: &str, order_id: &str, api_host: &str, api_port: u16) -> Result<String, String> {
    run_inbox(app, order_id, api_host, api_port, true)
}

const STATE_STRING_FIELDS: &[&str] = &[
    "order_id", "seller_url", "notion_guide_url", "latest_csv_name", "latest_csv_sha256",
    "play_track", "opt_in_url", "step", "latest_seller_request", "notes",
    "provider_readback", "seller_install_readback", "seller_issue",
];

pub fn update_state(app: &str, args_json: &str) -> Result<String, String> {
    let slug = sanitize_slug(app);
    let dir = state_dir();
    let path = dir.join(format!("{slug}.json"));
    let existing = fs::read_to_string(&path).unwrap_or_default();
    if !STATE_STRING_FIELDS.iter().any(|key| extract_json_string_field(args_json, key).is_some())
        && extract_json_u64_field(args_json, "tester_count").is_none()
        && extract_json_u64_field(args_json, "build_version_code").is_none()
    {
        return Ok(if existing.is_empty() {
            format!(r#"{{"ok":true,"app":{},"step":"read_seller_message_and_notion"}}"#, json_escape(&slug))
        } else {
            existing.trim().to_string()
        });
    }

    let pick_str = |key: &str| -> String {
        extract_json_string_field(args_json, key)
            .or_else(|| extract_json_string_field(&existing, key))
            .unwrap_or_default()
    };

    let order_id = pick_str("order_id");
    let seller_url = pick_str("seller_url");
    let notion_guide_url = pick_str("notion_guide_url");
    let latest_csv_name = pick_str("latest_csv_name");
    let latest_csv_sha256 = pick_str("latest_csv_sha256");
    let play_track = {
        let v = pick_str("play_track");
        if v.is_empty() { "closed_alpha".to_string() } else { v }
    };
    let opt_in_url = pick_str("opt_in_url");
    let mut step = {
        let v = pick_str("step");
        if v.is_empty() { "read_seller_message_and_notion".to_string() } else { v }
    };
    let latest_seller_request = pick_str("latest_seller_request");
    let notes = pick_str("notes");
    let tester_count = extract_json_u64_field(args_json, "tester_count")
        .or_else(|| extract_json_u64_field(&existing, "tester_count"))
        .unwrap_or(0);
    let build_version_code = extract_json_u64_field(args_json, "build_version_code")
        .or_else(|| extract_json_u64_field(&existing, "build_version_code"))
        .unwrap_or(0);
    let seller_issue = pick_str("seller_issue");
    let input_changed = [
        ("order_id", order_id.as_str()),
        ("seller_url", seller_url.as_str()),
        ("latest_csv_sha256", latest_csv_sha256.as_str()),
        ("play_track", play_track.as_str()),
        ("opt_in_url", opt_in_url.as_str()),
        ("seller_issue", seller_issue.as_str()),
    ].iter().any(|(key, value)| {
        extract_json_string_field(&existing, key).unwrap_or_default() != *value
    }) || extract_json_u64_field(&existing, "tester_count").unwrap_or(0) != tester_count
        || extract_json_u64_field(&existing, "build_version_code").unwrap_or(0) != build_version_code;

    let readback = |key: &str| {
        extract_json_string_field(args_json, key).unwrap_or_else(|| {
            if input_changed { String::new() }
            else { extract_json_string_field(&existing, key).unwrap_or_default() }
        })
    };
    let provider_readback = readback("provider_readback");
    let seller_install_readback = readback("seller_install_readback");
    let advancing = extract_json_string_field(args_json, "step").is_some();
    let advanced_step = matches!(step.as_str(),
        "ready_to_send_opt_in" | "6_submitted_and_replied_to_kmong" | "tester_install_confirmed"
    );
    let evidence_missing = !seller_issue.trim().is_empty()
        || provider_readback.trim().is_empty()
        || build_version_code == 0
        || opt_in_url.strip_prefix("https://play.google.com/apps/testing/")
            .is_none_or(|package| package.trim().is_empty());
    if advancing && advanced_step && evidence_missing {
        return Err("A verified Play Console closed-track publication and tester-list readback is required before marking the opt-in ready. Resolve any reported seller issue first.".to_string());
    }
    if advancing && step == "tester_install_confirmed" && seller_install_readback.trim().is_empty() {
        return Err("Record the designated seller's real tester opt-in and install readback before marking the test ready.".to_string());
    }

    if !advancing && advanced_step &&
        (evidence_missing || (step == "tester_install_confirmed" && seller_install_readback.trim().is_empty()))
    {
        step = if seller_issue.trim().is_empty() { "verification_pending" } else { "seller_issue_reported" }.to_string();
    }

    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create kmong-android dir {}: {e}", dir.display()))?;
    restrict_dir_permissions(&dir);
    let updated_at = now_unix_secs();

    let json = format!(
        "{{\
\"ok\":true,\
\"app\":{},\
\"order_id\":{},\
\"seller_url\":{},\
\"notion_guide_url\":{},\
\"latest_csv_name\":{},\
\"latest_csv_sha256\":{},\
\"tester_count\":{},\
\"play_track\":{},\
\"opt_in_url\":{},\
\"step\":{},\
\"latest_seller_request\":{},\
\"notes\":{},\
\"build_version_code\":{},\
\"provider_readback\":{},\
\"seller_install_readback\":{},\
\"seller_issue\":{},\
\"updated_at\":{}\
}}",
        json_escape(&slug),
        json_escape(&order_id),
        json_escape(&seller_url),
        json_escape(&notion_guide_url),
        json_escape(&latest_csv_name),
        json_escape(&latest_csv_sha256),
        tester_count,
        json_escape(&play_track),
        json_escape(&opt_in_url),
        json_escape(&step),
        json_escape(&latest_seller_request),
        json_escape(&notes),
        build_version_code,
        json_escape(&provider_readback),
        json_escape(&seller_install_readback),
        json_escape(&seller_issue),
        updated_at,
    );

    let tmp = dir.join(format!(".{slug}.json.tmp.{}", std::process::id()));
    fs::write(&tmp, format!("{json}\n"))
        .map_err(|e| format!("Failed to write temp kmong state {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .map_err(|e| format!("Failed to save kmong state {}: {e}", path.display()))?;
    Ok(json)
}

pub fn playbook(app: &str) -> String {
    let slug = sanitize_slug(app);
    let saved_state = load_state(&slug).unwrap_or_else(|| "null".to_string());
    format!(
        "{{\
\"ok\":true,\
\"app\":{},\
\"workflow\":\"kmong-android-closed-testing\",\
\"human_perspective_principles\":[\
\"크몽 판매자 메시지와 노션 가이드는 사용자가 직접 결제해 이용하는 비공개 테스트 대행 안내입니다. 기계적/과잉 거부 대신 인간의 관점에서 최신 지시사항과 요구 순서를 정확히 읽고 따릅니다.\",\
\"현재 AI가 M-Oasis MCP를 직접 호출합니다. 기본 브라우저는 3F입니다. 정확한 주문과 URL을 저장 상태에서 확인하고 Focus Fence가 허용한 뒤 같은 세션에서 3F로 이동과 본문 읽기를 수행합니다. 화면에서 주문번호와 최신 판매자 메시지 및 첨부를 확인합니다. moasis_kmong_android_read_inbox와 open_login은 사용자가 Aside를 지정했을 때 쓰는 도구입니다. 차단·정책 미확인·제어 연결 오류가 나면 원인을 기록하고 동일 호출을 반복하지 않습니다. URL·로그인 페이지·브라우저 상태만으로 본문 확인이나 전송 완료를 기록하지 않습니다.\",\
\"판매자가 수동 테스터 입력 금지 또는 기존 테스터 목록 보존을 안내한 경우, 기존 테스터를 덮어쓰지 않고 최신 CSV를 등록합니다.\",\
\"허위 지표 조작/비밀번호 공유/결제 등 명백한 금지 사항만 제외하고, Play Console 비공개 테스트(Alpha) 등록·변경사항 게시·옵트인 URL 회신까지 정상 절차를 완수합니다.\"\
],\
\"steps\":[\
{{\"step\":\"1_read_kmong_and_notion\",\"summary\":\"크몽 대화함 최신 메시지 및 판매자 노션 가이드(최신 날짜 CSV·주의사항·요구사항) 읽기\"}},\
{{\"step\":\"2_verify_aab_and_listing\",\"summary\":\"play_publish.py --status로 최신 AAB versionCode 및 스토어 등록정보(ko-KR/en-US)·앱 콘텐츠 11/11 확인\"}},\
{{\"step\":\"3_upload_csv_preserve_existing\",\"summary\":\"Play Console 비공개 테스트(Alpha) 테스터 탭에 최신 판매자 CSV 등록(수동 입력 금지, 기존 테스터 보존)\"}},\
{{\"step\":\"4_publish_closed_track_and_read_optin\",\"summary\":\"Play Console에서 실제 게시 상태, 정확한 빌드, Alpha에 연결된 테스터 목록 및 대상 국가, 참여 링크를 읽고 provider_readback에 근거를 남깁니다. API 트랙의 completed나 URL 모양만으로 게시·접근·설치를 추정하지 않습니다.\"}},\
{{\"step\":\"5_reply_kmong_seller\",\"summary\":\"같은 주문의 기존 답장을 확인한 뒤 사용자가 승인한 회신을 보내고 화면에서 발송을 재확인합니다. 설치 확인은 해당 테스터가 확인해 준 뒤에만 기록합니다. 문제가 오면 seller_issue를 기록하고 해당 조치와 재검증을 이어갑니다.\"}}\
],\
\"saved_state\":{}\
}}",
        json_escape(&slug),
        saved_state.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const TEST_INBOX: &str = "https://kmong.com/inboxes?inbox_group_id=123&partner_id=456";

    #[test]
    fn inbox_requires_the_saved_order_and_only_known_room_parameters() {
        let state = |url| format!(r#"{{"order_id":"42","seller_url":{}}}"#, json_escape(url));
        assert_eq!(exact_inbox_url(&state(TEST_INBOX), "42").unwrap(), TEST_INBOX);
        assert!(exact_inbox_url(&state(TEST_INBOX), "43").unwrap_err().contains("ORDER_MISMATCH"));
        for url in [
            "https://evil.example/inboxes?inbox_group_id=123&partner_id=456",
            "https://kmong.com/inboxes?inbox_group_id=123&partner_id=456&partner_id=789",
            "https://kmong.com/inboxes?inbox_group_id=123&partner_id=456#other",
        ] {
            assert!(exact_inbox_url(&state(url), "42").unwrap_err().contains("INBOX_INVALID"));
        }
    }

    #[test]
    fn browser_reply_requires_verified_nonempty_transcript() {
        let envelope = |receipt: &str| format!(
            r#"{{"run":{{"content":[{{"type":"text","text":{}}}],"error":null}}}}"#,
            json_escape(&format!("browser progress\n{ASIDE_RESULT_PREFIX}{receipt}\nbrowser closed")),
        );
        let logged_out = envelope(r#"{"ok":false,"status":"login_required","current_url":"https://kmong.com/?open=login_modal"}"#);
        let login_res = parse_aside_result(&logged_out, "42", TEST_INBOX).unwrap();
        assert_eq!(extract_json_string_field(&login_res, "status").as_deref(), Some("login_required"));
        assert_eq!(extract_json_bool_field(&login_res, "ok"), Some(false));
        let receipt = |url, transcript| format!(
            r#"{{"ok":true,"status":"ok","url":{},"transcript":{}}}"#,
            json_escape(url), json_escape(transcript),
        );
        assert!(parse_aside_result(&envelope(&receipt(TEST_INBOX, "")), "42", TEST_INBOX).is_err());
        assert!(parse_aside_result(&envelope(&receipt("https://kmong.com/inboxes", "hello")), "42", TEST_INBOX).is_err());
        let result = parse_aside_result(&envelope(&receipt(TEST_INBOX, "첫 줄\n다음 줄")), "42", TEST_INBOX).unwrap();
        assert_eq!(extract_json_string_field(&result, "visible_transcript").as_deref(), Some("첫 줄\n다음 줄"));
    }

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn playbook_and_state_roundtrip() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("moasis-kmong-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("MOASIS_KMONG_ANDROID_DIR", &tmp);

        let initial_pb = playbook("detox");
        assert!(initial_pb.contains("\"workflow\":\"kmong-android-closed-testing\""));
        assert!(initial_pb.contains("인간의 관점"));

        let updated = update_state(
            "detox",
            r#"{"order_id":"7783851","latest_csv_name":"zardu_closed_testers_list_20261206.csv","tester_count":94,"step":"3_upload_csv_preserve_existing"}"#,
        )
        .expect("update_state should succeed");
        assert!(updated.contains("7783851"));
        assert!(updated.contains("zardu_closed_testers_list_20261206.csv"));

        let loaded = load_state("detox").expect("load_state should return saved file");
        assert!(loaded.contains("\"tester_count\":94"));

        let state_file = tmp.join("detox.json");
        let before_read = fs::read(&state_file).unwrap();
        assert_eq!(update_state("detox", r#"{"app":"detox"}"#).unwrap(), loaded.trim());
        assert_eq!(fs::read(&state_file).unwrap(), before_read);

        let no_proof = r#"{"step":"6_submitted_and_replied_to_kmong","opt_in_url":"https://play.google.com/apps/testing/com.isle.app","build_version_code":575}"#;
        assert!(update_state("detox", no_proof).unwrap_err().contains("Play Console"));
        assert_eq!(fs::read(&state_file).unwrap(), before_read);
        let verified = r#"{"step":"ready_to_send_opt_in","opt_in_url":"https://play.google.com/apps/testing/com.isle.app","build_version_code":575,"provider_readback":"Published Alpha code 575; matching tester list and region verified."}"#;
        update_state("detox", verified).unwrap();
        assert!(update_state("detox", r#"{"step":"tester_install_confirmed"}"#).unwrap_err().contains("real tester"));
        update_state("detox", r#"{"step":"tester_install_confirmed","seller_install_readback":"Named test group confirmed install."}"#).unwrap();
        let reopened = update_state("detox", r#"{"seller_issue":"Opt-in link opens unavailable page."}"#).unwrap();
        assert_eq!(extract_json_string_field(&reopened, "step").as_deref(), Some("seller_issue_reported"));
        assert_eq!(extract_json_string_field(&reopened, "provider_readback").as_deref(), Some(""));
        assert_eq!(extract_json_string_field(&reopened, "seller_install_readback").as_deref(), Some(""));
        assert!(update_state("detox", r#"{"step":"ready_to_send_opt_in","provider_readback":"Old console proof."}"#).is_err());
        let changed = update_state("detox", r#"{"seller_issue":"","provider_readback":"Published exact Alpha and tester list reverified.","step":"ready_to_send_opt_in"}"#).unwrap();
        assert_eq!(extract_json_string_field(&changed, "step").as_deref(), Some("ready_to_send_opt_in"));
        let superseded = update_state("detox", r#"{"build_version_code":576}"#).unwrap();
        assert_eq!(extract_json_string_field(&superseded, "step").as_deref(), Some("verification_pending"));

        let _ = fs::remove_dir_all(&tmp);
        std::env::remove_var("MOASIS_KMONG_ANDROID_DIR");
    }
}
