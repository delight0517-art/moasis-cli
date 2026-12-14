const expected = new URL(expectedInbox);

function isOrderRoom(url) {
  return url.origin === expected.origin && url.pathname === expected.pathname
    && [...url.searchParams].length === 2
    && ["inbox_group_id", "partner_id"].every((key) =>
      url.searchParams.get(key) === expected.searchParams.get(key));
}

function isKmongLogin(url) {
  return url.origin === expected.origin && url.pathname === "/"
    && url.searchParams.get("open") === "login_modal"
    && url.searchParams.get("next_page") === "/inboxes"
    && [...url.searchParams].length === 2;
}

function report(status, transcript, currentUrl) {
  console.log("MOASIS_KMONG_RESULT " + JSON.stringify({
    ok: status === "ok", status, url: expectedInbox, current_url: currentUrl, transcript,
  }));
}

const openTabs = await listBrowserTabs();
const exactRooms = openTabs.filter((tab) => isOrderRoom(new URL(tab.url)));
const loginTabs = openTabs.filter((tab) => isKmongLogin(new URL(tab.url)));
let existing;
if (exactRooms.length === 1) existing = exactRooms[0];
else if (exactRooms.length === 0 && loginTabs.length === 1) existing = loginTabs[0];
const inbox = existing ? await attachBrowserTab(existing.targetId) : await openTab(expectedInbox);
let retainedLoginPage = false;
try {
  const current = new URL(inbox.url());
  if (current.origin === expected.origin &&
      (current.searchParams.get("open") === "login_modal" || /^\/login(?:\/|$)/.test(current.pathname))) {
    retainedLoginPage = keepLoginTab;
    report("login_required", "", current.href);
  } else if (!isOrderRoom(current)) {
    report("wrong_room", "", current.href);
  } else {
    const transcript = await inbox.evaluate(() => {
      // An ARIA log or live feed near the composer identifies the message history.
      // Never return other rooms or the whole page when its message region is unknown.
      const visible = (node) => node.getClientRects().length > 0
        && getComputedStyle(node).visibility === "visible";
      const composers = [...document.querySelectorAll("textarea, [contenteditable=true]")]
        .filter(visible);
      if (composers.length !== 1) return "";
      const composer = composers[0];
      let area = composer.parentElement;
      while (area && !area.matches("main, body, html")) {
        const logs = [...area.querySelectorAll('[role="log"], [aria-live="polite"][aria-label*="메시지"], [aria-live="polite"][aria-label*="message" i]')]
          .filter((node) => !node.contains(composer) && visible(node) && node.innerText.trim());
        if (logs.length === 1) return logs[0].innerText.trim().slice(-5000);
        if (logs.length > 1) break;
        area = area.parentElement;
      }
      return "";
    });
    const currentUrl = inbox.url();
    if (!isOrderRoom(new URL(currentUrl))) report("wrong_room", "", currentUrl);
    else if (!transcript) report("transcript_unavailable", "", currentUrl);
    else report("ok", transcript, currentUrl);
  }
} finally {
  if (!existing && !retainedLoginPage) await closeTab(inbox);
}
