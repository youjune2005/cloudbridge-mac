const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const GB = 1024 ** 3;

const ICON_FOLDER = `
<svg class="entry-ico" viewBox="0 0 20 20" fill="none">
  <path d="M2.5 6.2A2.2 2.2 0 0 1 4.7 4h3.2c.5 0 .97.23 1.28.62l.82 1.03c.2.25.5.4.82.4h4.48a2.2 2.2 0 0 1 2.2 2.2v6.05a2.2 2.2 0 0 1-2.2 2.2H4.7a2.2 2.2 0 0 1-2.2-2.2V6.2Z" fill="#bae6fd" stroke="#3898ff" stroke-width="1.3"/>
</svg>`;

const ICON_FILE = `
<svg class="entry-ico" viewBox="0 0 20 20" fill="none">
  <path d="M5.5 3h5.6L15 6.9V15.5A1.5 1.5 0 0 1 13.5 17h-8A1.5 1.5 0 0 1 4 15.5v-11A1.5 1.5 0 0 1 5.5 3Z" fill="#f0f9ff" stroke="#60a5fa" stroke-width="1.3"/>
  <path d="M11 3v4h4" stroke="#60a5fa" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round"/>
</svg>`;

function formatBytes(num) {
  if (num < 0 || Number.isNaN(num) || num === null || num === undefined) return "-";
  let val = Number(num);
  for (const unit of ["B", "KB", "MB", "GB", "TB"]) {
    if (val < 1024) {
      return unit === "B" ? `${Math.round(val)} B` : `${val.toFixed(1)} ${unit}`;
    }
    val /= 1024;
  }
  return `${val.toFixed(1)} PB`;
}

function parseIsoMs(isoStr) {
  if (!isoStr || typeof isoStr !== "string") return 0;
  const ms = Date.parse(isoStr);
  return Number.isNaN(ms) ? 0 : ms;
}

function formatShortDate(isoStr) {
  const ms = parseIsoMs(isoStr);
  if (!ms) return "-";
  const d = new Date(ms);
  const now = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  if (d.getFullYear() === now.getFullYear()) {
    return `${pad(d.getMonth() + 1)}/${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

function formatFullDate(isoStr) {
  const ms = parseIsoMs(isoStr);
  if (!ms) return "";
  const d = new Date(ms);
  const pad = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

function formatEta(seconds) {
  if (!Number.isFinite(seconds) || seconds <= 0) return "";
  const sec = Math.ceil(seconds);
  if (sec < 60) return `약 ${sec}초 남음`;
  const min = Math.floor(sec / 60);
  const remSec = sec % 60;
  if (min < 60) return remSec > 0 ? `약 ${min}분 ${remSec}초 남음` : `약 ${min}분 남음`;
  const hr = Math.floor(min / 60);
  const remMin = min % 60;
  return `약 ${hr}시간 ${remMin}분 남음`;
}

const ALLOWED_STATUS_KINDS = new Set(["folder", "local", "cloud", "api"]);

function createEntryIcon(isDir) {
  const tpl = document.createElement("template");
  tpl.innerHTML = (isDir ? ICON_FOLDER : ICON_FILE).trim();
  return tpl.content.firstElementChild;
}

function createEl(tag, className, text) {
  const el = document.createElement(tag);
  if (className) el.className = className;
  if (text !== undefined) el.textContent = String(text);
  return el;
}

function isBlockingModalOpen() {
  return [
    "wizard-backdrop",
    "report-backdrop",
    "transfer-confirm-backdrop",
    "confirm-backdrop",
    "prompt-backdrop",
  ].some((id) => {
    const el = document.getElementById(id);
    return el && !el.classList.contains("hidden");
  });
}

// #8: 일반 토스트는 모달(z-index: 50) 아래(z-index: 45)에 표시하고, 모달 내 입력 검증 토스트만 상단 중앙에 배치
function showToast(message, kind = "info", options = {}) {
  const inModal = Boolean(options.inModal);
  const stack = document.getElementById(inModal ? "toast-stack-modal" : "toast-stack");
  if (!stack) return;
  const el = document.createElement("div");
  el.className = `toast ${kind}`;
  el.textContent = message;
  stack.appendChild(el);
  setTimeout(() => {
    el.style.opacity = "0";
    el.style.transform = "translateY(-6px)";
    el.style.transition = "all 0.2s ease";
    setTimeout(() => el.remove(), 220);
  }, 3200);
}

function showConfirm(title, message, options = {}) {
  const {
    confirmText = "계속 진행",
    cancelText = "취소",
    danger = false,
  } = options;
  return new Promise((resolve) => {
    const backdrop = document.getElementById("confirm-backdrop");
    const yesBtn = document.getElementById("confirm-yes");
    const noBtn = document.getElementById("confirm-no");

    document.getElementById("confirm-title").textContent = title;
    document.getElementById("confirm-message").textContent = message;
    yesBtn.textContent = confirmText;
    noBtn.textContent = cancelText;
    yesBtn.classList.toggle("btn-danger-solid", Boolean(danger));
    yesBtn.classList.toggle("btn-primary", !danger);
    backdrop.classList.remove("hidden");

    const cleanup = (ans) => {
      backdrop.classList.add("hidden");
      yesBtn.removeEventListener("click", onYes);
      noBtn.removeEventListener("click", onNo);
      backdrop.removeEventListener("click", onBackdrop);
      document.removeEventListener("keydown", onKey);
      resolve(ans);
    };
    const onYes = () => cleanup(true);
    const onNo = () => cleanup(false);
    const onBackdrop = (ev) => {
      if (ev.target === backdrop) onNo();
    };
    const onKey = (ev) => {
      if (ev.key === "Escape") {
        ev.stopPropagation();
        onNo();
      }
    };

    yesBtn.addEventListener("click", onYes);
    noBtn.addEventListener("click", onNo);
    backdrop.addEventListener("click", onBackdrop);
    document.addEventListener("keydown", onKey);
  });
}

function showPrompt(title, message, defaultValue = "") {
  return new Promise((resolve) => {
    const backdrop = document.getElementById("prompt-backdrop");
    const input = document.getElementById("prompt-input");
    document.getElementById("prompt-title").textContent = title;
    document.getElementById("prompt-message").textContent = message;
    input.value = defaultValue;
    backdrop.classList.remove("hidden");
    input.focus();
    input.select();

    const okBtn = document.getElementById("prompt-ok");
    const cancelBtn = document.getElementById("prompt-cancel");

    const cleanup = (val) => {
      backdrop.classList.add("hidden");
      okBtn.removeEventListener("click", onOk);
      cancelBtn.removeEventListener("click", onCancel);
      backdrop.removeEventListener("click", onBackdrop);
      input.removeEventListener("keydown", onKey);
      resolve(val);
    };
    const onOk = () => cleanup(input.value);
    const onCancel = () => cleanup(null);
    const onBackdrop = (ev) => {
      if (ev.target === backdrop) onCancel();
    };
    const onKey = (ev) => {
      if (ev.key === "Enter") onOk();
      else if (ev.key === "Escape") {
        ev.stopPropagation();
        onCancel();
      }
    };

    okBtn.addEventListener("click", onOk);
    cancelBtn.addEventListener("click", onCancel);
    backdrop.addEventListener("click", onBackdrop);
    input.addEventListener("keydown", onKey);
  });
}

function nowTimeTag() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  return `[${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}]`;
}

// #17: 원문 오류에서 사용자 친화적 한국어 원인 요약 추출
function describeLoadError(err) {
  const raw = String(err || "").trim();
  const low = raw.toLowerCase();
  if (low.includes("token") || low.includes("oauth") || low.includes("unauthorized") || low.includes("401") || low.includes("expired")) {
    return "클라우드 인증 토큰이 만료되었거나 재로그인이 필요합니다.";
  }
  if (low.includes("permission") || low.includes("forbidden") || low.includes("403") || low.includes("access denied")) {
    return "이 폴더에 접근할 권한이 없습니다. macOS 또는 클라우드 권한을 확인해 주세요.";
  }
  if (low.includes("timeout") || low.includes("dns") || low.includes("no such host") || low.includes("connection") || low.includes("network") || low.includes("dial")) {
    return "네트워크 연결이 불안정하거나 클라우드 서버에 접속할 수 없습니다.";
  }
  if (low.includes("didn't find section") || low.includes("not found in config")) {
    return "아직 이 클라우드가 연결되지 않았습니다. 연결 마법사에서 계정을 등록해 주세요.";
  }
  if (raw.length > 0) {
    return raw.length > 120 ? `${raw.slice(0, 120)}…` : raw;
  }
  return "클라우드 연결 상태를 확인하거나 마법사에서 연결을 점검해 주세요.";
}

// #16: 하단 로그 독 접기/펼치기 + 미읽음 배지 + 마법사 로그 자동 펼침
let unreadLogCount = 0;

function updateLogToggleUI() {
  const dock = document.getElementById("bottom-dock");
  const btn = document.getElementById("btn-toggle-log");
  const badge = document.getElementById("log-count-badge");
  const arrow = document.getElementById("log-toggle-arrow");
  if (!dock || !btn) return;
  const collapsed = dock.classList.contains("log-collapsed");
  btn.setAttribute("aria-expanded", collapsed ? "false" : "true");
  if (arrow) arrow.textContent = collapsed ? "▾" : "▴";
  if (badge) {
    if (collapsed && unreadLogCount > 0) {
      badge.textContent = unreadLogCount > 99 ? "99+" : String(unreadLogCount);
      badge.classList.remove("hidden");
    } else {
      badge.classList.add("hidden");
    }
  }
}

function setLogCollapsed(collapsed) {
  const dock = document.getElementById("bottom-dock");
  if (!dock) return;
  dock.classList.toggle("log-collapsed", collapsed);
  if (!collapsed) {
    unreadLogCount = 0;
    const consoleEl = document.getElementById("log-console");
    if (consoleEl) consoleEl.scrollTop = consoleEl.scrollHeight;
  }
  updateLogToggleUI();
}

function appendLogLine(container, msg) {
  const line = document.createElement("div");
  line.className = "log-line";
  if (msg.includes("✅") || msg.includes("✓")) line.classList.add("ok");
  else if (msg.includes("❌")) line.classList.add("err");
  else if (msg.includes("🛡️")) line.classList.add("shield");
  else if (msg.includes("⚠️") || msg.includes("⏹")) line.classList.add("warn");
  else if (msg.includes("✨")) line.classList.add("fix");
  else if (msg.includes("🔒") || msg.includes("🧹") || msg.includes("🔍") || msg.includes("🧠")) line.classList.add("gate");
  line.textContent = `${nowTimeTag()} ${msg}`;
  container.appendChild(line);
  container.scrollTop = container.scrollHeight;

  if (container.id === "wiz-log") {
    container.classList.remove("is-empty");
  } else if (container.id === "log-console") {
    const dock = document.getElementById("bottom-dock");
    if (dock && dock.classList.contains("log-collapsed")) {
      if (msg.includes("❌")) {
        setLogCollapsed(false);
      } else {
        unreadLogCount += 1;
        updateLogToggleUI();
      }
    }
  }
}

// #19: 브레드크럼 상위 폴더 드롭다운 메뉴 제어
const crumbMenuEl = document.getElementById("crumb-menu");
function closeCrumbMenu() {
  if (crumbMenuEl && !crumbMenuEl.classList.contains("hidden")) {
    crumbMenuEl.classList.add("hidden");
    crumbMenuEl.replaceChildren();
  }
}

function openCrumbMenu(anchorBtn, hiddenSegments, onSelectPath) {
  if (!crumbMenuEl) return;
  const frag = document.createDocumentFragment();
  hiddenSegments.forEach(({ label, path }) => {
    const item = createEl("button", "crumb-menu-item", `📁 ${label}`);
    item.type = "button";
    item.title = `/${path}`;
    item.addEventListener("click", (ev) => {
      ev.stopPropagation();
      closeCrumbMenu();
      onSelectPath(path);
    });
    frag.appendChild(item);
  });
  crumbMenuEl.replaceChildren(frag);
  const rect = anchorBtn.getBoundingClientRect();
  crumbMenuEl.style.left = `${Math.max(8, Math.min(rect.left, window.innerWidth - 220))}px`;
  crumbMenuEl.style.top = `${Math.min(rect.bottom + 4, window.innerHeight - 160)}px`;
  crumbMenuEl.classList.remove("hidden");
}

// #15: 드래그 앤 드롭 페이로드 공유
let activeDragPayload = null;
let activeKeyboardPane = null;

class CloudPaneController {
  constructor(side) {
    this.side = side;
    this.endpoints = [];
    this.currentEndpoint = null;
    this.currentPath = "";
    this.entries = [];
    this.filteredEntries = [];
    this.selectedPaths = new Set();
    this.lastClickedIdx = null;
    this.focusedIdx = -1;
    this.loadingToken = 0;
    this.sizeCalcToken = 0;
    this.autoCalcTimer = null;
    this.dstRefreshTimer = null;
    this.folderSizeCache = new Map();
    this.lastPathByEndpoint = new Map();
    this.noticeTimer = null;
    this.lastEntriesSig = "";
    // #12: 정렬 상태 (기본 이름 오름차순, 폴더 우선)
    this.sortKey = "name";
    this.sortAsc = true;
    this.dragCounter = 0;

    this.selectEl = document.getElementById(`${side}-endpoint`);
    this.paneEl = document.getElementById(`pane-${side}`);
    this.lockBannerEl = document.getElementById(`${side}-lock-banner`);
    this.noticeEl = document.getElementById(`${side}-pane-notice`);
    this.upBtn = document.getElementById(`${side}-up`);
    this.refreshBtn = document.getElementById(`${side}-refresh`);
    this.finderBtn = document.getElementById(`${side}-finder`);
    this.crumbsEl = document.getElementById(`${side}-breadcrumbs`);
    this.filterEl = document.getElementById(`${side}-filter`);
    this.listHeadEl = document.getElementById(`${side}-list-head`);
    this.selectAllEl = document.getElementById(`${side}-select-all`);
    this.listEl = document.getElementById(`${side}-list`);
    this.summaryEl = document.getElementById(`${side}-summary`);
    this.selectedInfoEl = document.getElementById(`${side}-selected-info`);
    this.clearHiddenBtn = document.getElementById(`${side}-clear-hidden`);
    this.calcSizeBtn = document.getElementById(`${side}-calc-size`);
    this.mkdirBtn = document.getElementById(`${side}-mkdir`);
    this.dropOverlayEl = document.getElementById(`${side}-drop-overlay`);
    this.dropLabelEl = document.getElementById(`${side}-drop-label`);

    this.selectEl.addEventListener("change", () => this.onEndpointChange());
    this.upBtn.addEventListener("click", () => this.goUp());
    this.refreshBtn.addEventListener("click", () => this.refresh());
    this.finderBtn.addEventListener("click", () => this.openFinder());
    this.filterEl.addEventListener("input", () => {
      if (isTransferring) return;
      this.focusedIdx = -1;
      this.renderList();
    });
    this.selectAllEl.addEventListener("change", () => this.toggleSelectAll());
    this.calcSizeBtn.addEventListener("click", () => this.calculateSelectedSize(false));
    this.mkdirBtn.addEventListener("click", () => this.createFolderInCurrent());
    if (this.clearHiddenBtn) {
      this.clearHiddenBtn.addEventListener("click", () => this.clearHiddenSelections());
    }

    // #6: 활성 키보드 패널 추적
    if (this.paneEl) {
      this.paneEl.addEventListener("mousedown", () => {
        activeKeyboardPane = this;
      });
      this.paneEl.addEventListener("focusin", () => {
        activeKeyboardPane = this;
      });
    }

    // #9: 파일 목록 빈 공간 클릭 시 선택 해제
    this.listEl.addEventListener("click", (ev) => {
      if (isTransferring) return;
      if (ev.target === this.listEl && this.selectedPaths.size > 0) {
        this.clearSelectionQuiet();
      }
    });

    // #12: 정렬 헤더 버튼 바인딩
    if (this.listHeadEl) {
      this.listHeadEl.querySelectorAll(".col-sort-btn").forEach((btn) => {
        btn.addEventListener("click", () => {
          const key = btn.dataset.sort;
          if (!key) return;
          if (this.sortKey === key) {
            this.sortAsc = !this.sortAsc;
          } else {
            this.sortKey = key;
            this.sortAsc = key === "name" || key === "status";
          }
          this.updateSortHeaderUI();
          this.renderList();
        });
      });
    }

    // #15: 반대편 패널에서 드래그 앤 드롭 수신
    if (this.paneEl) {
      this.paneEl.addEventListener("dragenter", (ev) => {
        if (!this.canAcceptDrop()) return;
        ev.preventDefault();
        this.dragCounter += 1;
        this.showDropOverlay(true);
      });
      this.paneEl.addEventListener("dragover", (ev) => {
        if (!this.canAcceptDrop()) return;
        ev.preventDefault();
        if (ev.dataTransfer) ev.dataTransfer.dropEffect = "copy";
      });
      this.paneEl.addEventListener("dragleave", () => {
        if (this.dragCounter > 0) this.dragCounter -= 1;
        if (this.dragCounter === 0) this.showDropOverlay(false);
      });
      this.paneEl.addEventListener("drop", (ev) => {
        ev.preventDefault();
        this.dragCounter = 0;
        this.showDropOverlay(false);
        if (!this.canAcceptDrop()) return;
        const srcPane = activeDragPayload.side === "left" ? leftPane : rightPane;
        activeDragPayload = null;
        startTransfer(srcPane, this, false);
      });
    }
  }

  canAcceptDrop() {
    return Boolean(
      activeDragPayload &&
        activeDragPayload.side !== this.side &&
        !isTransferring &&
        !isPreflighting &&
        !isCleaningCancelRemnants &&
        this.currentEndpoint
    );
  }

  showDropOverlay(show) {
    if (!this.paneEl || !this.dropOverlayEl) return;
    this.paneEl.classList.toggle("drop-target", show);
    this.dropOverlayEl.classList.toggle("hidden", !show);
    if (show && this.dropLabelEl && activeDragPayload) {
      const srcPane = activeDragPayload.side === "left" ? leftPane : rightPane;
      const cnt = Math.max(1, srcPane.getSelectedItems().length);
      const dstFolder = this.currentPath ? `/${this.currentPath}` : "/(루트)";
      this.dropLabelEl.textContent = `놓아서 ${dstFolder}에 복사 (${cnt}개)`;
    }
  }

  updateSortHeaderUI() {
    if (!this.listHeadEl) return;
    this.listHeadEl.querySelectorAll(".col-sort-btn").forEach((btn) => {
      const active = btn.dataset.sort === this.sortKey;
      btn.classList.toggle("active", active);
      const ind = btn.querySelector(".sort-ind");
      if (ind) ind.textContent = active ? (this.sortAsc ? "▲" : "▼") : "";
    });
  }

  // #20: Mode A / Mode B에 따라 Finder 버튼 툴팁 동적 안내
  updateFinderButtonState() {
    const isBridge = Boolean(this.currentEndpoint && this.currentEndpoint.is_local_bridge);
    this.finderBtn.disabled = isTransferring || !isBridge;
    if (!this.currentEndpoint) {
      this.finderBtn.title = "연결된 드라이브가 없습니다";
    } else if (!isBridge) {
      this.finderBtn.title = "Mode A(API 직접 연결)는 Mac에 로컬 폴더가 없어 Finder 열기를 지원하지 않습니다";
    } else if (isTransferring) {
      this.finderBtn.title = "전송 중에는 Finder 열기가 일시 잠겨 있습니다";
    } else {
      this.finderBtn.title = "현재 로컬 브리지 폴더를 Finder에서 열기";
    }
  }

  makeEndpointStorageKey(ep) {
    if (!ep) return "";
    return `${ep.key}|${ep.fs}|${ep.is_local_bridge ? "B" : "A"}`;
  }

  rememberCurrentPath() {
    if (this.currentEndpoint) {
      this.lastPathByEndpoint.set(
        this.makeEndpointStorageKey(this.currentEndpoint),
        this.currentPath
      );
    }
  }

  showInlineNotice(message, durationMs = 8000) {
    if (!this.noticeEl) return;
    if (this.noticeTimer) {
      clearTimeout(this.noticeTimer);
      this.noticeTimer = null;
    }
    this.noticeEl.textContent = message;
    this.noticeEl.classList.remove("hidden");
    this.noticeTimer = setTimeout(() => {
      this.noticeTimer = null;
      this.clearInlineNotice();
    }, Math.max(6000, durationMs));
  }

  clearInlineNotice() {
    if (this.noticeTimer) {
      clearTimeout(this.noticeTimer);
      this.noticeTimer = null;
    }
    if (this.noticeEl) {
      this.noticeEl.classList.add("hidden");
      this.noticeEl.textContent = "";
    }
  }

  clearSelectionQuiet() {
    this.selectedPaths.clear();
    this.lastClickedIdx = null;
    this.selectAllEl.checked = false;
    this.syncRowSelectionUI(true);
  }

  // #9: 검색 필터로 숨겨진 선택 항목 일괄 해제
  clearHiddenSelections() {
    if (isTransferring) return;
    const visibleSet = new Set(this.filteredEntries.map((e) => e.rel_path));
    let removed = 0;
    for (const p of Array.from(this.selectedPaths)) {
      if (!visibleSet.has(p)) {
        this.selectedPaths.delete(p);
        removed += 1;
      }
    }
    if (removed > 0) {
      showToast(`필터로 숨겨진 선택 ${removed}개를 해제했습니다.`, "info");
      this.syncRowSelectionUI();
    }
  }

  setNavigationLocked(locked) {
    if (this.paneEl) this.paneEl.classList.toggle("is-locked", locked);
    if (this.lockBannerEl) this.lockBannerEl.classList.toggle("hidden", !locked);
    this.selectEl.disabled = locked;
    this.refreshBtn.disabled = locked;
    this.filterEl.disabled = locked;
    this.selectAllEl.disabled = locked;
    this.upBtn.disabled = locked || this.currentPath === "";
    this.updateFinderButtonState();
    this.mkdirBtn.disabled = locked || !this.currentEndpoint;
    if (locked) {
      this.calcSizeBtn.disabled = true;
      if (this.clearHiddenBtn) this.clearHiddenBtn.disabled = true;
    } else if (this.clearHiddenBtn) {
      this.clearHiddenBtn.disabled = false;
    }
    this.crumbsEl.querySelectorAll(".crumb").forEach((btn) => {
      btn.disabled = locked;
    });
    this.listEl.querySelectorAll('.dir-open-btn, input[type="checkbox"]').forEach((el) => {
      el.disabled = locked;
    });
    this.listEl.querySelectorAll(".file-row").forEach((row) => {
      row.draggable = !locked;
    });
  }

  computeEntriesSignature(entries, showHidden) {
    return (
      `${this.currentPath}|${showHidden ? "1" : "0"}::` +
      entries
        .map(
          (e) =>
            `${e.rel_path}|${e.size}|${e.mod_time || ""}|${e.is_dir ? 1 : 0}|${e.status_kind}|${e.status_label}|${e.fixed_name || ""}`
        )
        .join("\n")
    );
  }

  async reloadEndpoints(endpoints, preferProvider = null, preservePathIfSame = false) {
    const prevKey = this.currentEndpoint ? this.currentEndpoint.key : null;
    const prevFs = this.currentEndpoint ? this.currentEndpoint.fs : null;
    const prevProvider = preferProvider || (this.currentEndpoint ? this.currentEndpoint.provider : null);

    this.endpoints = endpoints;
    this.selectEl.innerHTML = "";

    let targetIdx = 0;
    let keyMatched = false;
    let provMatched = false;

    endpoints.forEach((ep, i) => {
      const opt = document.createElement("option");
      opt.value = String(i);
      opt.textContent = ep.label;
      this.selectEl.appendChild(opt);
      if (prevKey && ep.key === prevKey) {
        targetIdx = i;
        keyMatched = true;
      } else if (!keyMatched && !provMatched && prevProvider && ep.provider === prevProvider) {
        targetIdx = i;
        provMatched = true;
      }
    });

    if (endpoints.length > 0) {
      this.selectEl.selectedIndex = targetIdx;
      const nextEp = endpoints[targetIdx];
      const sameConnection = preservePathIfSame && prevKey === nextEp.key && prevFs === nextEp.fs;
      if (!sameConnection && this.currentEndpoint) {
        this.rememberCurrentPath();
      }
      this.currentEndpoint = nextEp;
      this.selectEl.title = this.currentEndpoint.detail_name
        ? `${this.currentEndpoint.detail_name} (${this.currentEndpoint.fs})`
        : this.currentEndpoint.label;
      this.updateFinderButtonState();
      if (sameConnection) {
        await this.refreshQuiet();
      } else {
        this.currentPath = this.lastPathByEndpoint.get(this.makeEndpointStorageKey(nextEp)) || "";
        this.folderSizeCache.clear();
        this.clearInlineNotice();
        await this.refresh();
      }
    } else {
      this.currentEndpoint = null;
      this.selectEl.title = "";
      this.updateFinderButtonState();
      this.entries = [];
      this.folderSizeCache.clear();
      this.clearInlineNotice();
      this.renderList();
    }
    if (typeof updateSafetyBadge === "function") updateSafetyBadge();
  }

  // #3: 드라이브 변경 시 변경된 쪽 선택만 초기화하고 반대편(출발지) 선택은 유지 + 새 도착 경로 안내
  async onEndpointChange() {
    if (isTransferring) return;
    const idx = Number(this.selectEl.value);
    const ep = this.endpoints[idx];
    if (!ep) return;
    this.rememberCurrentPath();
    this.currentEndpoint = ep;
    this.selectEl.title = ep.detail_name ? `${ep.detail_name} (${ep.fs})` : ep.label;
    this.currentPath = this.lastPathByEndpoint.get(this.makeEndpointStorageKey(ep)) || "";
    this.filterEl.value = "";
    this.folderSizeCache.clear();
    this.clearInlineNotice();
    this.updateFinderButtonState();
    this.selectedPaths.clear();
    this.focusedIdx = -1;

    const otherPane = this.side === "left" ? rightPane : leftPane;
    const otherHasSelection = otherPane && otherPane.getSelectedItems().length > 0;
    if (otherHasSelection) {
      lastActivePaneSide = otherPane.side;
      const dstPathHint = this.currentPath ? `/${this.currentPath}` : "/(루트)";
      showToast(
        `도착 드라이브가 '${ep.label} ${dstPathHint}'(으)로 변경되었습니다. 전송 전 도착 폴더를 확인해 주세요.`,
        "info"
      );
    }

    await this.refresh();
    if (typeof updateTransferRailButtons === "function") updateTransferRailButtons();
    if (typeof updateSafetyBadge === "function") updateSafetyBadge();
    if (typeof scheduleAdaptiveGuardPreview === "function") scheduleAdaptiveGuardPreview();
  }

  async goUp() {
    if (isTransferring || !this.currentPath) return;
    this.clearInlineNotice();
    const parts = this.currentPath.split("/").filter(Boolean);
    parts.pop();
    this.currentPath = parts.join("/");
    this.rememberCurrentPath();
    this.filterEl.value = "";
    this.focusedIdx = -1;
    await this.refresh();
  }

  async navigateTo(path) {
    if (isTransferring) return;
    closeCrumbMenu();
    this.clearInlineNotice();
    this.currentPath = path;
    this.rememberCurrentPath();
    this.filterEl.value = "";
    this.focusedIdx = -1;
    await this.refresh();
  }

  async openFinder() {
    const ep = this.currentEndpoint;
    if (!ep || !ep.is_local_bridge || !ep.local_root) return;
    const target = this.currentPath ? `${ep.local_root}/${this.currentPath}` : ep.local_root;
    try {
      await invoke("open_in_finder", { path: target });
    } catch (e) {
      showToast(`Finder 열기 실패: ${e}`, "err");
    }
  }

  renderBreadcrumbs() {
    this.crumbsEl.innerHTML = "";
    const fullPathDisplay = this.currentPath ? `/${this.currentPath}` : "/ (루트)";
    this.crumbsEl.title = fullPathDisplay;

    const rootBtn = document.createElement("button");
    rootBtn.type = "button";
    rootBtn.className = `crumb ${this.currentPath === "" ? "current" : ""}`;
    rootBtn.textContent = "루트";
    rootBtn.title = "루트 폴더로 이동";
    rootBtn.disabled = isTransferring;
    rootBtn.addEventListener("click", () => this.navigateTo(""));
    this.crumbsEl.appendChild(rootBtn);

    const parts = this.currentPath.split("/").filter(Boolean);
    const appendSep = () => {
      const sep = document.createElement("span");
      sep.className = "crumb-sep";
      sep.textContent = "/";
      this.crumbsEl.appendChild(sep);
    };

    // #19: 깊은 경로의 '…' 버튼 클릭 시 숨겨진 모든 상위 폴더를 선택할 수 있는 드롭다운 메뉴 표시
    let startIdx = 0;
    if (parts.length > 3) {
      appendSep();
      const hiddenCount = parts.length - 2;
      const hiddenSegments = [];
      for (let i = 0; i < hiddenCount; i++) {
        hiddenSegments.push({
          label: parts[i],
          path: parts.slice(0, i + 1).join("/"),
        });
      }
      const ellBtn = document.createElement("button");
      ellBtn.type = "button";
      ellBtn.className = "crumb crumb-ellipsis";
      ellBtn.textContent = "…";
      ellBtn.title = `숨겨진 상위 경로 ${hiddenCount}개 보기`;
      ellBtn.disabled = isTransferring;
      ellBtn.addEventListener("click", (ev) => {
        ev.stopPropagation();
        openCrumbMenu(ellBtn, hiddenSegments, (targetPath) => this.navigateTo(targetPath));
      });
      this.crumbsEl.appendChild(ellBtn);
      startIdx = parts.length - 2;
    }

    for (let idx = startIdx; idx < parts.length; idx++) {
      const seg = parts[idx];
      appendSep();
      const target = parts.slice(0, idx + 1).join("/");
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = `crumb ${idx === parts.length - 1 ? "current" : ""}`;
      btn.textContent = seg;
      btn.title = `/${target}`;
      btn.disabled = isTransferring;
      btn.addEventListener("click", () => this.navigateTo(target));
      this.crumbsEl.appendChild(btn);
    }
    this.crumbsEl.scrollLeft = this.crumbsEl.scrollWidth;
  }

  scheduleQuietRefresh(delayMs = 400) {
    if (this.dstRefreshTimer) return;
    this.dstRefreshTimer = setTimeout(() => {
      this.dstRefreshTimer = null;
      this.refreshQuiet();
    }, delayMs);
  }

  isMissingDirError(err) {
    const msg = String(err || "").toLowerCase();
    return (
      msg.includes("directory not found") ||
      msg.includes("object not found") ||
      msg.includes("no such file") ||
      msg.includes("not a directory")
    );
  }

  async handleMissingCurrentDir(isNestedFallback = false) {
    const parts = this.currentPath.split("/").filter(Boolean);
    parts.pop();
    this.currentPath = parts.join("/");
    this.rememberCurrentPath();
    this.filterEl.value = "";
    this.selectedPaths.clear();
    const wentToRoot = this.currentPath === "";
    const msg = wentToRoot
      ? "이전 폴더가 더 이상 없어 루트 폴더로 이동했습니다."
      : "이전 폴더가 더 이상 없어 상위 폴더로 이동했습니다.";
    this.showInlineNotice(`ℹ️ ${msg}`, 8000);
    if (!isNestedFallback || wentToRoot) {
      showToast(msg, "warn");
    }
    await this.refresh({ preserveNotice: true, fromMissingRecovery: true });
  }

  async refreshQuiet(isAutoPoll = false) {
    if (!this.currentEndpoint) return;
    if (isAutoPoll && (isTransferring || isPreflighting || isCleaningCancelRemnants)) return;
    const myToken = ++this.loadingToken;
    const showHidden = Boolean(document.getElementById("chk-show-hidden")?.checked);
    try {
      const entries = await invoke("list_directory", {
        fs: this.currentEndpoint.fs,
        remote: this.currentPath,
        isLocalBridge: this.currentEndpoint.is_local_bridge,
        localRoot: this.currentEndpoint.local_root,
        showHidden,
      });
      if (myToken !== this.loadingToken) return;
      const sig = this.computeEntriesSignature(entries, showHidden);
      if (isAutoPoll && sig === this.lastEntriesSig) return;
      this.lastEntriesSig = sig;
      const validPaths = new Set(entries.map((e) => e.rel_path));
      for (const p of Array.from(this.selectedPaths)) {
        if (!validPaths.has(p)) this.selectedPaths.delete(p);
      }
      this.entries = entries;
      this.rememberCurrentPath();
      this.renderList();
    } catch (e) {
      if (myToken !== this.loadingToken) return;
      if (this.currentPath && this.isMissingDirError(e)) {
        await this.handleMissingCurrentDir();
      }
    }
  }

  async refresh(opts = {}) {
    if (!this.currentEndpoint) return;
    if (isTransferring && !opts.fromMissingRecovery) return;
    const { preserveNotice = false, fromMissingRecovery = false } = opts;
    if (!preserveNotice) {
      this.clearInlineNotice();
    }
    const myToken = ++this.loadingToken;
    const showHidden = Boolean(document.getElementById("chk-show-hidden")?.checked);
    this.selectedPaths.clear();
    this.lastClickedIdx = null;
    this.focusedIdx = -1;
    this.selectAllEl.checked = false;
    this.renderBreadcrumbs();
    this.upBtn.disabled = isTransferring || this.currentPath === "";
    this.updateFinderButtonState();

    this.listEl.innerHTML = `
      <div class="shimmer-list">
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
      </div>`;
    this.summaryEl.textContent = "불러오는 중...";
    this.updateSelectionSummary();

    try {
      const entries = await invoke("list_directory", {
        fs: this.currentEndpoint.fs,
        remote: this.currentPath,
        isLocalBridge: this.currentEndpoint.is_local_bridge,
        localRoot: this.currentEndpoint.local_root,
        showHidden,
      });
      if (myToken !== this.loadingToken) return;
      this.entries = entries;
      this.lastEntriesSig = this.computeEntriesSignature(entries, showHidden);
      this.rememberCurrentPath();
      this.renderList();
    } catch (e) {
      if (myToken !== this.loadingToken) return;
      if (this.currentPath && this.isMissingDirError(e)) {
        await this.handleMissingCurrentDir(fromMissingRecovery);
        return;
      }
      this.entries = [];
      this.filteredEntries = [];
      const isMissing = this.isMissingDirError(e);
      const placeholder = createEl("div", "pane-placeholder error");
      placeholder.appendChild(
        createEl("strong", "", isMissing ? "이 폴더가 더 이상 없습니다" : "폴더를 불러오지 못했습니다")
      );
      // #17: 구체적 원인 요약 + 즉시 복구 CTA 버튼 제공
      placeholder.appendChild(
        createEl(
          "span",
          "pane-error-detail",
          isMissing
            ? "상위 폴더로 이동하거나 새로고침해 주세요."
            : describeLoadError(e)
        )
      );
      const actions = createEl("div", "pane-error-actions");
      const retryBtn = createEl("button", "btn btn-soft", "다시 시도");
      retryBtn.type = "button";
      retryBtn.addEventListener("click", () => this.refresh());
      const wizBtn = createEl("button", "btn btn-primary", "연결 마법사 열기");
      wizBtn.type = "button";
      wizBtn.addEventListener("click", () => openWizard());
      actions.append(retryBtn, wizBtn);
      placeholder.appendChild(actions);

      this.listEl.replaceChildren(placeholder);
      this.summaryEl.textContent = isMissing ? "폴더 없음" : "연결 확인 필요";
      this.updateSelectionSummary();
    }
  }

  sortEntries(list) {
    const dir = this.sortAsc ? 1 : -1;
    const key = this.sortKey;
    return [...list].sort((a, b) => {
      if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
      let cmp = 0;
      if (key === "size") {
        cmp = (a.size || 0) - (b.size || 0);
      } else if (key === "mod_time") {
        cmp = parseIsoMs(a.mod_time) - parseIsoMs(b.mod_time);
      } else if (key === "status") {
        cmp = String(a.status_label || "").localeCompare(String(b.status_label || ""), "ko");
      }
      if (cmp === 0) {
        const na = String(a.fixed_name || a.name || "");
        const nb = String(b.fixed_name || b.name || "");
        cmp = na.localeCompare(nb, "ko", { numeric: true, sensitivity: "base" });
      }
      return cmp * dir;
    });
  }

  renderList() {
    const qRaw = this.filterEl.value.trim();
    const q = qRaw.toLowerCase();
    const qNfc = qRaw.normalize("NFC").toLowerCase();
    const matched = q
      ? this.entries.filter((e) => {
          const orig = String(e.name || "");
          const fixed = String(e.fixed_name || "");
          return (
            orig.toLowerCase().includes(q) ||
            orig.normalize("NFC").toLowerCase().includes(qNfc) ||
            (fixed && (fixed.toLowerCase().includes(q) || fixed.normalize("NFC").toLowerCase().includes(qNfc)))
          );
        })
      : this.entries;
    this.filteredEntries = this.sortEntries(matched);
    if (this.focusedIdx >= this.filteredEntries.length) {
      this.focusedIdx = this.filteredEntries.length - 1;
    }

    if (this.filteredEntries.length === 0) {
      const placeholder = createEl("div", "pane-placeholder");
      placeholder.appendChild(
        createEl("span", "", q ? "검색 결과가 없습니다." : "이 폴더가 비어 있습니다.")
      );
      this.listEl.replaceChildren(placeholder);
      this.summaryEl.textContent = q
        ? `검색 0개 / 전체 ${this.entries.length}개`
        : `항목 ${this.entries.length}개`;
      this.selectAllEl.checked = false;
      this.updateSelectionSummary();
      return;
    }

    const frag = document.createDocumentFragment();
    this.filteredEntries.forEach((entry, idx) => {
      const row = document.createElement("div");
      const isSel = this.selectedPaths.has(entry.rel_path);
      const isKbFocus = idx === this.focusedIdx;
      row.className = `file-row ${entry.is_dir ? "is-dir" : ""} ${entry.is_hidden ? "is-hidden" : ""} ${isSel ? "selected" : ""} ${isKbFocus ? "kb-focus" : ""}`;
      row.dataset.index = String(idx);
      row.setAttribute("role", "option");
      row.setAttribute("aria-selected", isSel ? "true" : "false");
      row.tabIndex = -1;
      row.draggable = !isTransferring;

      // #15: 행 드래그 시작 (선택된 행을 끌면 선택 전체, 비선택 행을 끌면 해당 항목 자동 선택 후 드래그)
      row.addEventListener("dragstart", (ev) => {
        if (isTransferring || isPreflighting) {
          ev.preventDefault();
          return;
        }
        if (!this.selectedPaths.has(entry.rel_path)) {
          this.selectedPaths.clear();
          this.selectedPaths.add(entry.rel_path);
          lastActivePaneSide = this.side;
          clearOppositePaneSelection(this.side);
          this.syncRowSelectionUI(true);
        }
        activeDragPayload = { side: this.side, relPath: entry.rel_path };
        row.classList.add("dragging");
        if (ev.dataTransfer) {
          ev.dataTransfer.effectAllowed = "copy";
          ev.dataTransfer.setData("text/plain", entry.rel_path);
        }
      });
      row.addEventListener("dragend", () => {
        row.classList.remove("dragging");
        activeDragPayload = null;
        leftPane.dragCounter = 0;
        rightPane.dragCounter = 0;
        leftPane.showDropOverlay(false);
        rightPane.showDropOverlay(false);
      });

      const cbLabel = createEl("label", "cb-wrap");
      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.checked = isSel;
      cb.disabled = isTransferring;
      cb.setAttribute("aria-label", `${entry.fixed_name || entry.name} 선택`);
      cbLabel.append(cb, createEl("span", "cb-box"));

      const nameCell = createEl("div", "file-name-cell");
      nameCell.appendChild(createEntryIcon(entry.is_dir));

      if (entry.needs_name_fix && entry.fixed_name) {
        const stack = createEl("div", "entry-name-stack");
        const topLine = createEl("div", "entry-name-top");
        const fixedSpan = createEl("span", "entry-name", entry.fixed_name);
        fixedSpan.title = `전송 후 보정 이름: ${entry.fixed_name}\n원래 이름: ${entry.name}\n사유: ${entry.fix_reason || ""}`;
        const fixTag = createEl("span", "fix-tag", "보정 예정");
        fixTag.title = `전송 시 자동 보정: ${entry.name} → ${entry.fixed_name} (${entry.fix_reason || ""})`;
        topLine.append(fixedSpan, fixTag);

        const origSub = createEl(
          "span",
          "entry-orig-sub",
          `원본: ${entry.name}${entry.fix_reason ? ` (${entry.fix_reason})` : ""}`
        );
        origSub.title = `원래 파일명: ${entry.name}`;
        stack.append(topLine, origSub);
        nameCell.appendChild(stack);
      } else {
        const hasReplacement = entry.name.includes("\uFFFD");
        const displayName = hasReplacement ? `${entry.name} (이름을 읽을 수 없음)` : entry.name;
        const nameSpan = createEl("span", "entry-name", displayName);
        nameSpan.title = String(entry.name);
        nameCell.appendChild(nameSpan);
      }

      if (entry.is_dir) {
        const openBtn = createEl("button", "dir-open-btn");
        openBtn.type = "button";
        openBtn.disabled = isTransferring;
        openBtn.title = "폴더 열기 (또는 폴더 행 더블클릭 / Enter)";
        openBtn.setAttribute("aria-label", `${entry.fixed_name || entry.name} 폴더 열기`);
        openBtn.append(
          createEl("span", "dir-open-full", "열기 ›"),
          createEl("span", "dir-open-short", "›")
        );
        openBtn.addEventListener("click", (ev) => {
          ev.stopPropagation();
          if (isTransferring) return;
          this.navigateTo(entry.rel_path);
        });
        openBtn.addEventListener("dblclick", (ev) => ev.stopPropagation());
        nameCell.appendChild(openBtn);
      }

      const mtimeSpan = createEl("span", "entry-mtime", formatShortDate(entry.mod_time));
      const fullDate = formatFullDate(entry.mod_time);
      if (fullDate) mtimeSpan.title = `수정일: ${fullDate}`;

      const sizeSpan = createEl("span", "entry-size", entry.is_dir ? "-" : formatBytes(entry.size));
      if (entry.is_dir) {
        sizeSpan.title = "폴더를 선택하면 내부 파일 수와 총 용량을 자동으로 계산합니다.";
      }
      const safeKind = ALLOWED_STATUS_KINDS.has(entry.status_kind) ? entry.status_kind : "api";
      const statusSpan = createEl("span", `status-pill ${safeKind}`, entry.status_label);
      if (entry.status_tooltip) {
        statusSpan.title = entry.status_tooltip;
      }

      row.append(cbLabel, nameCell, mtimeSpan, sizeSpan, statusSpan);

      let cbShiftHeld = false;
      cbLabel.addEventListener("pointerdown", (ev) => {
        cbShiftHeld = ev.shiftKey;
      });
      cbLabel.addEventListener("click", (ev) => {
        ev.stopPropagation();
      });
      cbLabel.addEventListener("dblclick", (ev) => {
        ev.stopPropagation();
      });
      cb.addEventListener("change", () => {
        if (isTransferring) {
          cb.checked = this.selectedPaths.has(entry.rel_path);
          return;
        }
        activeKeyboardPane = this;
        this.focusedIdx = idx;
        if (cbShiftHeld && this.lastClickedIdx !== null) {
          const [start, end] = [Math.min(this.lastClickedIdx, idx), Math.max(this.lastClickedIdx, idx)];
          for (let i = start; i <= end; i++) {
            const rel = this.filteredEntries[i].rel_path;
            if (cb.checked) this.selectedPaths.add(rel);
            else this.selectedPaths.delete(rel);
          }
        } else if (cb.checked) {
          this.selectedPaths.add(entry.rel_path);
        } else {
          this.selectedPaths.delete(entry.rel_path);
        }
        cbShiftHeld = false;
        this.lastClickedIdx = idx;
        if (this.selectedPaths.size > 0) {
          lastActivePaneSide = this.side;
          clearOppositePaneSelection(this.side);
        }
        this.syncRowSelectionUI();
      });

      row.addEventListener("click", (ev) => {
        if (isTransferring) return;
        activeKeyboardPane = this;
        this.focusedIdx = idx;
        if (ev.shiftKey && this.lastClickedIdx !== null) {
          const [start, end] = [Math.min(this.lastClickedIdx, idx), Math.max(this.lastClickedIdx, idx)];
          for (let i = start; i <= end; i++) {
            this.selectedPaths.add(this.filteredEntries[i].rel_path);
          }
        } else if (ev.metaKey || ev.ctrlKey) {
          if (this.selectedPaths.has(entry.rel_path)) this.selectedPaths.delete(entry.rel_path);
          else this.selectedPaths.add(entry.rel_path);
        } else if (this.selectedPaths.size === 1 && this.selectedPaths.has(entry.rel_path)) {
          // #9: 단독 선택된 행을 다시 클릭하면 즉시 선택 해제
          this.selectedPaths.clear();
        } else {
          this.selectedPaths.clear();
          this.selectedPaths.add(entry.rel_path);
        }
        this.lastClickedIdx = idx;
        if (this.selectedPaths.size > 0) {
          lastActivePaneSide = this.side;
          clearOppositePaneSelection(this.side);
        }
        this.syncRowSelectionUI();
      });

      row.addEventListener("dblclick", (ev) => {
        if (isTransferring) return;
        if (ev.target && ev.target.closest(".cb-wrap")) return;
        if (entry.is_dir) {
          this.navigateTo(entry.rel_path);
        }
      });

      frag.appendChild(row);
    });

    this.listEl.innerHTML = "";
    this.listEl.appendChild(frag);
    this.summaryEl.textContent = q
      ? `검색 ${this.filteredEntries.length}개 / 전체 ${this.entries.length}개`
      : `항목 ${this.entries.length}개`;
    this.selectAllEl.checked =
      this.filteredEntries.length > 0 &&
      this.filteredEntries.every((e) => this.selectedPaths.has(e.rel_path));
    this.updateSelectionSummary();
  }

  // #6: 키보드 탐색용 포커스 이동
  moveKeyboardFocus(delta, extendSelection = false) {
    if (isTransferring || this.filteredEntries.length === 0) return;
    let nextIdx = this.focusedIdx;
    if (nextIdx < 0) {
      nextIdx = delta > 0 ? 0 : this.filteredEntries.length - 1;
    } else {
      nextIdx = Math.max(0, Math.min(this.filteredEntries.length - 1, nextIdx + delta));
    }
    this.focusedIdx = nextIdx;
    const entry = this.filteredEntries[nextIdx];
    if (extendSelection && entry) {
      this.selectedPaths.add(entry.rel_path);
      lastActivePaneSide = this.side;
      clearOppositePaneSelection(this.side);
      this.syncRowSelectionUI();
    } else {
      this.syncRowSelectionUI(true);
    }
    const rowEl = this.listEl.querySelector(`.file-row[data-index="${nextIdx}"]`);
    if (rowEl) {
      rowEl.scrollIntoView({ block: "nearest" });
    }
  }

  toggleFocusedRowSelection() {
    if (isTransferring || this.filteredEntries.length === 0) return;
    if (this.focusedIdx < 0) this.focusedIdx = 0;
    const entry = this.filteredEntries[this.focusedIdx];
    if (!entry) return;
    if (this.selectedPaths.has(entry.rel_path)) {
      this.selectedPaths.delete(entry.rel_path);
    } else {
      this.selectedPaths.add(entry.rel_path);
      lastActivePaneSide = this.side;
      clearOppositePaneSelection(this.side);
    }
    this.lastClickedIdx = this.focusedIdx;
    this.syncRowSelectionUI();
  }

  activateFocusedRow() {
    if (isTransferring || this.filteredEntries.length === 0) return;
    if (this.focusedIdx < 0) return;
    const entry = this.filteredEntries[this.focusedIdx];
    if (!entry) return;
    if (entry.is_dir) {
      this.navigateTo(entry.rel_path);
    } else {
      this.toggleFocusedRowSelection();
    }
  }

  selectAllVisible() {
    if (isTransferring || this.filteredEntries.length === 0) return;
    this.filteredEntries.forEach((e) => this.selectedPaths.add(e.rel_path));
    lastActivePaneSide = this.side;
    clearOppositePaneSelection(this.side);
    this.syncRowSelectionUI();
  }

  toggleSelectAll() {
    if (isTransferring) {
      this.selectAllEl.checked =
        this.filteredEntries.length > 0 &&
        this.filteredEntries.every((e) => this.selectedPaths.has(e.rel_path));
      return;
    }
    if (this.selectAllEl.checked) {
      this.filteredEntries.forEach((e) => this.selectedPaths.add(e.rel_path));
      if (this.filteredEntries.length > 0) {
        lastActivePaneSide = this.side;
        clearOppositePaneSelection(this.side);
      }
    } else {
      this.filteredEntries.forEach((e) => this.selectedPaths.delete(e.rel_path));
    }
    this.syncRowSelectionUI();
  }

  syncRowSelectionUI(skipAutoCalc = false) {
    const rows = this.listEl.querySelectorAll(".file-row");
    rows.forEach((row) => {
      const idx = Number(row.dataset.index);
      const entry = this.filteredEntries[idx];
      if (!entry) return;
      const sel = this.selectedPaths.has(entry.rel_path);
      row.classList.toggle("selected", sel);
      row.classList.toggle("kb-focus", idx === this.focusedIdx);
      row.setAttribute("aria-selected", sel ? "true" : "false");
      const cb = row.querySelector('input[type="checkbox"]');
      if (cb) cb.checked = sel;
    });
    this.selectAllEl.checked =
      this.filteredEntries.length > 0 &&
      this.filteredEntries.every((e) => this.selectedPaths.has(e.rel_path));
    this.updateSelectionSummary(skipAutoCalc);
  }

  buildFixedNameSelectionMeta(selected) {
    const fixable = selected.filter((it) => it.needs_name_fix && it.fixed_name);
    if (fixable.length === 0) return { suffix: "", tooltip: "" };
    if (fixable.length === 1) {
      const it = fixable[0];
      return {
        suffix: ` · 보정: ${it.fixed_name}`,
        tooltip: `원래 이름: ${it.name}\n전송 후 보정 이름: ${it.fixed_name}${it.fix_reason ? `\n사유: ${it.fix_reason}` : ""}`,
      };
    }
    return {
      suffix: ` · 이름 보정 ${fixable.length}개`,
      tooltip: fixable.map((it) => `${it.name} → ${it.fixed_name}`).join("\n"),
    };
  }

  updateSelectionSummary(skipAutoCalc = false) {
    this.sizeCalcToken += 1;
    if (this.autoCalcTimer) {
      clearTimeout(this.autoCalcTimer);
      this.autoCalcTimer = null;
    }
    const selected = this.getSelectedItems();
    const hiddenSelected = this.getHiddenSelectedCount();

    this.mkdirBtn.disabled = isTransferring || !this.currentEndpoint;
    this.mkdirBtn.title = isTransferring
      ? "전송 중에는 폴더를 만들 수 없습니다"
      : "현재 폴더에 새 폴더 만들기";

    // #9: 숨겨진 선택 해제 버튼 표시
    if (this.clearHiddenBtn) {
      if (hiddenSelected > 0) {
        this.clearHiddenBtn.textContent = `숨김 ${hiddenSelected}개 해제`;
        this.clearHiddenBtn.classList.remove("hidden");
        this.clearHiddenBtn.disabled = isTransferring;
      } else {
        this.clearHiddenBtn.classList.add("hidden");
      }
    }

    const hiddenSuffix = hiddenSelected > 0 ? ` · 숨김 ${hiddenSelected}개` : "";
    const fixMeta = this.buildFixedNameSelectionMeta(selected);
    let shouldAutoCalc = false;

    if (selected.length === 0) {
      this.selectedInfoEl.textContent =
        hiddenSelected > 0 ? `선택 없음 (숨김 ${hiddenSelected}개)` : "선택 없음";
      this.selectedInfoEl.title =
        hiddenSelected > 0
          ? `검색 필터로 숨겨진 항목 ${hiddenSelected}개가 선택되어 있습니다(전송 제외).`
          : "";
      this.calcSizeBtn.classList.add("hidden");
    } else {
      const dirCount = selected.filter((it) => it.is_dir).length;
      const fileCount = selected.length - dirCount;
      const fileBytes = selected.reduce((sum, it) => sum + (it.is_dir ? 0 : it.size), 0);
      if (dirCount === 0) {
        this.selectedInfoEl.textContent = `${fileCount}개 (${formatBytes(fileBytes)})${fixMeta.suffix}${hiddenSuffix}`;
        this.selectedInfoEl.title = fixMeta.tooltip || this.selectedInfoEl.textContent;
        this.calcSizeBtn.classList.add("hidden");
      } else {
        const cacheKey = this.makeSelectionCacheKey(selected);
        const cached = this.folderSizeCache.get(cacheKey);
        if (cached) {
          this.selectedInfoEl.textContent =
            (fileCount === 0
              ? `폴더 ${cached.dir_count}개 · ${formatBytes(cached.total_bytes)} (${cached.file_count}개)`
              : `폴더 ${cached.dir_count}+파일 ${fileCount} · 총 ${formatBytes(cached.total_bytes)}`) +
            fixMeta.suffix +
            hiddenSuffix;
          this.selectedInfoEl.title =
            (fileCount === 0
              ? `선택 폴더 ${cached.dir_count}개 · 내부 파일 ${cached.file_count}개 (${formatBytes(cached.total_bytes)})`
              : `선택 전체 (폴더 ${cached.dir_count}개 + 파일 ${fileCount}개) · 총 ${formatBytes(cached.total_bytes)} (파일 ${cached.file_count}개)`) +
            (fixMeta.tooltip ? `\n${fixMeta.tooltip}` : "");
          this.calcSizeBtn.classList.remove("hidden");
          this.calcSizeBtn.disabled = isTransferring;
          this.calcSizeBtn.textContent = "재계산";
        } else {
          this.selectedInfoEl.textContent =
            (fileCount === 0
              ? `폴더 ${dirCount}개 · 계산 중...`
              : `폴더 ${dirCount}+파일 ${fileCount} (${formatBytes(fileBytes)}+ · 계산 중...)`) +
            fixMeta.suffix +
            hiddenSuffix;
          this.selectedInfoEl.title = fixMeta.tooltip || this.selectedInfoEl.textContent;
          this.calcSizeBtn.classList.remove("hidden");
          this.calcSizeBtn.disabled = true;
          this.calcSizeBtn.textContent = "계산 중...";
          if (!skipAutoCalc && !isTransferring) {
            shouldAutoCalc = true;
          }
        }
      }
    }
    if (typeof updateTransferRailButtons === "function") updateTransferRailButtons();
    if (typeof updateSafetyBadge === "function") updateSafetyBadge();
    if (typeof scheduleAdaptiveGuardPreview === "function") scheduleAdaptiveGuardPreview();

    // #21: 연속 폴더 체크 시 재귀 용량 계산 220ms 디바운스
    if (shouldAutoCalc) {
      this.autoCalcTimer = setTimeout(() => {
        this.autoCalcTimer = null;
        this.calculateSelectedSize(true);
      }, 220);
    }
  }

  makeSelectionCacheKey(selected) {
    const epKey = this.currentEndpoint ? `${this.currentEndpoint.key}|${this.currentEndpoint.fs}` : "";
    return `${epKey}::${selected.map((it) => it.rel_path).sort().join("|")}`;
  }

  async calculateSelectedSize(isAuto = false) {
    const selected = this.getSelectedItems();
    if (!this.currentEndpoint || selected.length === 0 || isTransferring) return;
    const myCalcToken = ++this.sizeCalcToken;
    const cacheKey = this.makeSelectionCacheKey(selected);
    const directDirCount = selected.filter((it) => it.is_dir).length;
    const directFileCount = selected.length - directDirCount;
    const hiddenSelected = this.getHiddenSelectedCount();
    const hiddenSuffix = hiddenSelected > 0 ? ` · 숨김 ${hiddenSelected}개` : "";
    const fixMeta = this.buildFixedNameSelectionMeta(selected);
    this.calcSizeBtn.disabled = true;
    this.calcSizeBtn.textContent = "계산 중...";
    try {
      const res = await invoke("calculate_selection_size", {
        ep: this.currentEndpoint,
        items: selected.map(({ name, rel_path, is_dir, size, mod_time }) => ({
          name,
          rel_path,
          is_dir,
          size,
          mod_time: mod_time || null,
        })),
      });
      if (myCalcToken !== this.sizeCalcToken) return;
      this.folderSizeCache.set(cacheKey, res);
      if (directFileCount === 0) {
        this.selectedInfoEl.textContent =
          `폴더 ${res.dir_count}개 · ${formatBytes(res.total_bytes)} (${res.file_count}개)` +
          fixMeta.suffix +
          hiddenSuffix;
        this.selectedInfoEl.title = `선택 폴더 ${res.dir_count}개 · 내부 파일 ${res.file_count}개 (${formatBytes(res.total_bytes)})`;
      } else {
        this.selectedInfoEl.textContent =
          `폴더 ${res.dir_count}+파일 ${directFileCount} · 총 ${formatBytes(res.total_bytes)}` +
          fixMeta.suffix +
          hiddenSuffix;
        this.selectedInfoEl.title = `선택 전체 (폴더 ${res.dir_count}개 + 파일 ${directFileCount}개) · 총 ${formatBytes(res.total_bytes)} (파일 ${res.file_count}개)`;
      }
      this.calcSizeBtn.textContent = "재계산";
      if (typeof scheduleAdaptiveGuardPreview === "function") {
        scheduleAdaptiveGuardPreview();
      }
    } catch (e) {
      if (myCalcToken !== this.sizeCalcToken) return;
      this.selectedInfoEl.textContent = isAuto
        ? `폴더 ${directDirCount}개 · 용량 확인 실패`
        : "용량 확인 실패";
      this.calcSizeBtn.textContent = "용량 계산";
      if (!isAuto) {
        showToast(`폴더 용량 계산 실패: ${e}`, "err");
      }
    } finally {
      if (myCalcToken === this.sizeCalcToken) {
        this.calcSizeBtn.disabled = isTransferring;
      }
    }
  }

  async createFolderInCurrent() {
    if (!this.currentEndpoint || isTransferring) return;
    const name = await showPrompt("새 폴더 만들기", "생성할 폴더 이름을 입력해 주세요.", "");
    if (name === null || !name.trim()) return;
    const trimmed = name.trim();
    try {
      await invoke("create_folder", {
        ep: this.currentEndpoint,
        parentDir: this.currentPath,
        name: trimmed,
      });
      const newRel = this.currentPath ? `${this.currentPath}/${trimmed}` : trimmed;
      appendLogLine(logConsole, `📁 새 폴더 생성: ${this.currentEndpoint.label} /${newRel}`);
      showToast(`폴더 '${trimmed}'을(를) 생성했습니다.`, "ok");
      await this.refreshQuiet();
      this.clearSelectionQuiet();
    } catch (e) {
      showToast(`폴더 생성 실패: ${e}`, "err");
    }
  }

  getSelectedItems() {
    return this.filteredEntries
      .filter((e) => this.selectedPaths.has(e.rel_path))
      .map((e) => ({
        name: e.name,
        display_name: e.fixed_name || e.name,
        fixed_name: e.fixed_name || null,
        fix_reason: e.fix_reason || null,
        needs_name_fix: Boolean(e.needs_name_fix),
        status_kind: e.status_kind || "api",
        rel_path: e.rel_path,
        is_dir: e.is_dir,
        size: e.size,
        mod_time: e.mod_time || null,
      }));
  }

  getHiddenSelectedCount() {
    const visibleSet = new Set(this.filteredEntries.map((e) => e.rel_path));
    const entrySet = new Set(this.entries.map((e) => e.rel_path));
    let count = 0;
    for (const p of this.selectedPaths) {
      if (entrySet.has(p) && !visibleSet.has(p)) count += 1;
    }
    return count;
  }
}

// 앱 상태
const leftPane = new CloudPaneController("left");
const rightPane = new CloudPaneController("right");
activeKeyboardPane = leftPane;

const logConsole = document.getElementById("log-console");
const progressFill = document.getElementById("progress-fill");
const progressMetricsEl = document.getElementById("progress-metrics");
const statusText = document.getElementById("status-text");
const ssdFreeText = document.getElementById("ssd-free-text");

const modeEls = {
  gdrive: document.getElementById("mode-gdrive"),
  onedrive: document.getElementById("mode-onedrive"),
  icloud: document.getElementById("mode-icloud"),
};

let isTransferring = false;
let isPreflighting = false;
let isCleaningCancelRemnants = false;
let wizardBusy = false;
let wizardRemotes = new Set();
let activeWizardTab = "gdrive";
let icloudContinueState = null;
let lastTransferReport = null;
let lastReportSrcSide = null;
let lastReportSrcPath = null;
let reportFilter = "all";
let guardPreviewTimer = null;
let lastActivePaneSide = "left";
let currentTransferStage = "idle";
let lastActiveStageBeforeEnd = "copy";
let activeTransferSrcPane = null;
let activeTransferSrcPath = "";
let lastTransferProgressPct = 0;
let lastTransferProgressMsg = "";
let transferEstTotalBytes = 0;
let transferStartTime = 0;
let lastLiveSpeed = 0;
let lastLiveFileBytes = 0;
let lastLiveFileSize = 0;

function clearOppositePaneSelection(activeSide) {
  const other = activeSide === "left" ? rightPane : leftPane;
  if (other && other.selectedPaths.size > 0) {
    other.clearSelectionQuiet();
  }
}

// #11: 하단 프로그레스 바 통합 텔레메트리 (%, 누적 용량, 순간 속도, ETA)
function updateProgressMetrics({ pct = 0, doneBytes = 0, totalBytes = 0, speed = 0 } = {}) {
  if (!progressMetricsEl) return;
  if (!isTransferring) {
    progressMetricsEl.textContent = "";
    progressMetricsEl.classList.add("hidden");
    return;
  }
  const parts = [`${Math.max(0, Math.min(100, Math.round(pct)))}%`];
  const refTotal = totalBytes > 0 ? totalBytes : transferEstTotalBytes;
  if (refTotal > 0 && doneBytes > 0) {
    const cappedDone = Math.min(doneBytes, refTotal);
    parts.push(`${formatBytes(cappedDone)} / ${formatBytes(refTotal)}`);
  } else if (refTotal > 0) {
    parts.push(formatBytes(refTotal));
  }
  if (speed > 0) {
    parts.push(`${formatBytes(speed)}/s`);
    if (refTotal > doneBytes) {
      const etaStr = formatEta((refTotal - doneBytes) / speed);
      if (etaStr) parts.push(etaStr);
    }
  }
  progressMetricsEl.textContent = parts.join(" · ");
  progressMetricsEl.classList.remove("hidden");
}

function renderAdaptiveGuardPlan(plan, selectionMeta = null) {
  if (!plan) return;
  const batchEl = document.getElementById("ag-batch");
  const resEl = document.getElementById("ag-reserve");
  const speedEl = document.getElementById("ag-speed");
  const pillEl = document.getElementById("auto-guard-pill");
  const selWrap = document.getElementById("ag-selected-wrap");
  const selSep = document.getElementById("ag-selected-sep");
  const selEl = document.getElementById("ag-selected");
  if (!batchEl || !resEl) return;

  const batchGb = plan.batch_limit_bytes / GB;
  const reserveGb = plan.reserve_bytes / GB;
  const freeGb = plan.free_bytes / GB;
  const totalGb = plan.total_bytes / GB;
  const availGb = plan.avail_buffer_bytes / GB;
  const speedMb = plan.speed_bps / (1024 * 1024);

  if (selWrap && selSep && selEl) {
    if (!isTransferring && selectionMeta && selectionMeta.count > 0) {
      if (selectionMeta.hasDirs && selectionMeta.cachedFolderBytes !== null && selectionMeta.cachedFolderBytes !== undefined) {
        if (selectionMeta.fileCount === 0) {
          selEl.textContent = `폴더 ${selectionMeta.dirCount}개 · ${formatBytes(selectionMeta.cachedFolderBytes)}`;
        } else {
          selEl.textContent = `${selectionMeta.count}개 · ${formatBytes(selectionMeta.cachedFolderBytes)}`;
        }
      } else if (selectionMeta.hasDirs && selectionMeta.fileCount === 0) {
        selEl.textContent = `폴더 ${selectionMeta.dirCount}개`;
      } else if (selectionMeta.hasDirs) {
        selEl.textContent = `${selectionMeta.count}개 · ${formatBytes(selectionMeta.fileBytes)}+`;
      } else {
        selEl.textContent = `${selectionMeta.count}개 · ${formatBytes(selectionMeta.fileBytes)}`;
      }
      selWrap.classList.remove("hidden");
      selSep.classList.remove("hidden");
    } else {
      selWrap.classList.add("hidden");
      selSep.classList.add("hidden");
    }
  }

  batchEl.textContent = plan.batch_limit_bytes > 0 ? `${batchGb.toFixed(batchGb < 1 ? 2 : 1)} GB` : "부족";
  resEl.textContent = `${reserveGb.toFixed(1)} GB`;

  // #11: 실시간 속도는 하단 프로그레스 바 옆 통합 텔레메트리에서 표시하므로 상단 속도 칩 중복 숨김
  if (speedEl) speedEl.classList.add("hidden");

  const speedNote = plan.speed_measured
    ? `실측 전송 속도: ${speedMb.toFixed(1)} MB/s`
    : `초기 기준 속도: ${speedMb.toFixed(0)} MB/s (전송 시작 후 실측 자동 보정)`;
  pillEl.title =
    `자동 용량 보호 설정 (한 번에 Mac 임시 공간으로 처리할 최대 묶음 크기)\n` +
    `• Mac SSD: 여유 ${freeGb.toFixed(1)} GB / 전체 ${totalGb.toFixed(0)} GB\n` +
    `• 최소 여유 공간: ${reserveGb.toFixed(1)} GB (활용 버퍼 ${availGb.toFixed(1)} GB, ×${plan.disk_multiplier})\n` +
    `• ${speedNote}\n` +
    `• 1회 처리 한도: ${batchGb.toFixed(2)} GB (최대 ${plan.max_files_per_batch}개 파일/묶음)`;
}

async function refreshAdaptiveGuardPreview() {
  if (isTransferring) return;
  try {
    const lSel = leftPane.getSelectedItems();
    const rSel = rightPane.getSelectedItems();
    const activePane =
      lastActivePaneSide === "right"
        ? rSel.length > 0
          ? rightPane
          : leftPane
        : lSel.length > 0
          ? leftPane
          : rightPane;
    const chosen = activePane === rightPane ? rSel : lSel;
    const dirCount = chosen.filter((it) => it.is_dir).length;
    const fileCount = chosen.length - dirCount;
    const fileBytes = chosen.reduce((sum, it) => sum + (it.is_dir ? 0 : it.size), 0);
    const cachedFolder =
      dirCount > 0 ? activePane.folderSizeCache.get(activePane.makeSelectionCacheKey(chosen)) : null;

    const bothBridge = Boolean(
      leftPane.currentEndpoint &&
        rightPane.currentEndpoint &&
        leftPane.currentEndpoint.is_local_bridge &&
        rightPane.currentEndpoint.is_local_bridge
    );
    const allChosenLocalFiles =
      chosen.length > 0 && chosen.every((it) => !it.is_dir && it.status_kind === "local");
    const previewMultiplier = bothBridge ? (allChosenLocalFiles ? 1 : 2) : 1;

    const plan = await invoke("get_adaptive_guard_preview", {
      remainingBytes: 0,
      remainingFiles: 0,
      diskMultiplier: previewMultiplier,
    });
    renderAdaptiveGuardPlan(plan, {
      count: chosen.length,
      dirCount,
      fileCount,
      hasDirs: dirCount > 0,
      fileBytes,
      cachedFolderBytes: cachedFolder ? cachedFolder.total_bytes : null,
    });
  } catch (_) {
    // 무시
  }
}

function scheduleAdaptiveGuardPreview() {
  if (guardPreviewTimer) clearTimeout(guardPreviewTimer);
  guardPreviewTimer = setTimeout(() => {
    guardPreviewTimer = null;
    refreshAdaptiveGuardPreview();
  }, 80);
}

const STAGE_ORDER = ["copy", "verify", "sync_gate", "commit"];

function updateStageStepper(stage, skippedStages = []) {
  currentTransferStage = stage;
  const skippedSet = new Set(skippedStages || []);
  const chips = document.querySelectorAll("#stage-stepper .stage-chip");
  chips.forEach((c) => {
    c.classList.remove("active", "done", "skipped", "delayed", "cancelled", "failed");
    const base = c.dataset.baseLabel || c.textContent;
    if (skippedSet.has(c.dataset.stage) && stage !== "idle") {
      c.textContent = `${base} (생략)`;
    } else {
      c.textContent = base;
    }
  });

  if (stage === "idle") return;

  if (stage === "skipped_only") {
    chips.forEach((c) => {
      if (skippedSet.has(c.dataset.stage)) c.classList.add("skipped");
    });
    return;
  }

  if (stage === "delayed") {
    chips.forEach((c) => {
      const st = c.dataset.stage;
      if (skippedSet.has(st)) c.classList.add("skipped");
      else if (st === "sync_gate") c.classList.add("delayed");
      else if (st === "copy" || st === "verify") c.classList.add("done");
    });
    return;
  }

  if (stage === "done") {
    chips.forEach((c) => {
      if (skippedSet.has(c.dataset.stage)) c.classList.add("skipped");
      else c.classList.add("done");
    });
    return;
  }

  if (stage === "cancelled" || stage === "failed") {
    const stopIdx = Math.max(0, STAGE_ORDER.indexOf(lastActiveStageBeforeEnd));
    chips.forEach((c) => {
      const st = c.dataset.stage;
      const idx = STAGE_ORDER.indexOf(st);
      if (skippedSet.has(st)) c.classList.add("skipped");
      else if (idx >= 0 && idx < stopIdx) c.classList.add("done");
      else if (idx === stopIdx) c.classList.add(stage);
    });
    return;
  }

  lastActiveStageBeforeEnd = stage;
  const activeIdx = STAGE_ORDER.indexOf(stage);
  chips.forEach((c) => {
    const st = c.dataset.stage;
    const idx = STAGE_ORDER.indexOf(st);
    if (skippedSet.has(st)) c.classList.add("skipped");
    else if (idx >= 0 && idx < activeIdx) c.classList.add("done");
    else if (idx === activeIdx) c.classList.add("active");
  });
}

function getReportTotalItems(report) {
  if (!report) return 0;
  return (report.total_files || 0) + (report.total_dirs || 0);
}

function updateReportTrigger(report) {
  const btn = document.getElementById("btn-open-report");
  const txtEl = document.getElementById("btn-open-report-text");
  const totalFiles = report ? report.total_files || 0 : 0;
  const totalDirs = report ? report.total_dirs || 0 : 0;
  const totalItems = totalFiles + totalDirs;
  if (!report || totalItems === 0) {
    btn.classList.add("hidden");
    return;
  }
  btn.classList.remove("hidden", "ok", "warn");
  const isVerifiedMove = report.report_kind === "verified_move";
  let label = "전송 결과 리포트";
  if (isVerifiedMove) {
    if (report.protected_count > 0 || (report.cloud_error_count || 0) > 0) {
      btn.classList.add("warn");
      label = `검증 리포트 (원본 보호 ${report.protected_count}건)`;
    } else if (totalFiles === 0 && totalDirs > 0) {
      btn.classList.add("ok");
      label = `검증 리포트 (폴더 ${report.dir_completed_count || totalDirs}/${totalDirs} 확인)`;
    } else if (totalDirs > 0) {
      btn.classList.add("ok");
      label = `검증 리포트 (파일 ${report.verified_count}/${totalFiles} · 폴더 ${totalDirs})`;
    } else {
      btn.classList.add("ok");
      label = `검증 리포트 (${report.verified_count}/${totalFiles} 확인)`;
    }
  } else if (report.skipped_count === totalItems) {
    btn.classList.add("warn");
    label = `결과 리포트 (건너뜀 ${report.skipped_count}건)`;
  } else if (report.cloud_delayed_count > 0 || (report.cloud_error_count || 0) > 0) {
    btn.classList.add("warn");
    label = `결과 리포트 (주의 ${report.cloud_delayed_count + (report.cloud_error_count || 0)}건)`;
  } else if (totalFiles === 0 && totalDirs > 0) {
    btn.classList.add("ok");
    label = `결과 리포트 (폴더 ${totalDirs}건)`;
  } else {
    btn.classList.add("ok");
    label = `결과 리포트 (${totalItems}건)`;
  }
  if (txtEl) txtEl.textContent = label;
}

function getReportAttentionItems(report) {
  if (!report || !Array.isArray(report.items)) return [];
  const isVerifiedMove = report.report_kind === "verified_move";
  return report.items.filter((it) => {
    if (isVerifiedMove) {
      return !it.verified || it.source_action === "protected" || it.skipped || it.cloud_sync_state === "error";
    }
    return it.skipped || it.cloud_sync_state === "delayed" || it.cloud_sync_state === "unsupported" || it.cloud_sync_state === "error";
  });
}

function renderReportModal(report) {
  if (!report) return;
  const isVerifiedMove = report.report_kind === "verified_move";
  const totalFiles = report.total_files || 0;
  const totalDirs = report.total_dirs || 0;
  const totalItems = totalFiles + totalDirs;
  const dirCompleted = report.dir_completed_count || 0;
  const dirDeleted = report.dir_deleted_count || 0;
  const onlyDirs = totalFiles === 0 && totalDirs > 0;

  const tableWrap = document.getElementById("report-table-wrap");
  if (tableWrap) {
    tableWrap.classList.toggle("no-hash", !isVerifiedMove || onlyDirs);
  }
  const titleEl = document.getElementById("report-title");
  const subEl = document.getElementById("report-subtitle");
  const footEl = document.getElementById("report-foot-note");
  const algoEl = document.getElementById("report-algo-pill");
  const colResultEl = document.getElementById("report-col-result");
  const tabBtns = document.querySelectorAll("#report-filter-tabs .wiz-tab");
  const retryBtn = document.getElementById("report-retry-btn");

  const allItems = Array.isArray(report.items) ? report.items : [];
  const okItems = allItems.filter((it) =>
    isVerifiedMove
      ? it.verified && it.source_action !== "protected" && it.cloud_sync_state !== "error"
      : !it.skipped && it.cloud_sync_state !== "delayed" && it.cloud_sync_state !== "unsupported" && it.cloud_sync_state !== "error"
  );
  const attnItems = getReportAttentionItems(report);

  // #14: 필터 탭에 실시간 건수 표시
  if (tabBtns[0]) tabBtns[0].textContent = `전체 (${allItems.length})`;

  if (isVerifiedMove) {
    titleEl.textContent = "무결성 검증 이동 리포트";
    if (colResultEl) colResultEl.textContent = "검증 결과";
    if (onlyDirs) {
      subEl.textContent =
        report.protected_count > 0
          ? `총 ${totalDirs}개 폴더 중 ${dirDeleted}개 원본 빈 폴더 정리를 마쳤고, ${report.protected_count}개는 안전을 위해 보존했습니다.`
          : `총 ${totalDirs}개 폴더가 도착지에 만들어졌고 원본 빈 폴더 정리가 완료되었습니다.`;
      algoEl.textContent = "검증 기준: 도착 빈 폴더 생성 확인 후 원본 빈 폴더 정리";
    } else if (totalDirs > 0) {
      subEl.textContent =
        report.protected_count > 0
          ? `총 파일 ${totalFiles}개 · 폴더 ${totalDirs}개 중 파일 ${report.deleted_count}개·폴더 ${dirDeleted}개 원본 정리 완료, ${report.protected_count}개는 원본을 보존했습니다.`
          : `총 파일 ${totalFiles}개 · 폴더 ${totalDirs}개가 도착지에 안전하게 전송 및 검증되어 원본 정리가 완료되었습니다.`;
      algoEl.textContent = report.hash_algo
        ? `검증 기준: ${report.hash_algo.toUpperCase()} 해시 + 바이트 크기`
        : "검증 기준: 파일 존재 + 바이트 크기 (실용형)";
    } else {
      subEl.textContent =
        report.protected_count > 0
          ? `총 ${totalFiles}개 파일 중 ${report.deleted_count}개 검증·삭제 완료, ${report.protected_count}개는 안전을 위해 원본을 보존했습니다.`
          : `총 ${totalFiles}개 파일이 도착지에 안전하게 전송 및 검증되어 원본 정리가 완료되었습니다.`;
      algoEl.textContent = report.hash_algo
        ? `검증 기준: ${report.hash_algo.toUpperCase()} 해시 + 바이트 크기`
        : "검증 기준: 파일 존재 + 바이트 크기 (실용형)";
    }
    footEl.textContent = "검증에 실패하거나 동기화가 미확정된 파일은 원본이 절대 삭제되지 않습니다.";
    if (tabBtns[1]) tabBtns[1].textContent = `검증 완료 (${okItems.length})`;
    if (tabBtns[2]) tabBtns[2].textContent = `원본 보호/주의 (${attnItems.length})`;
  } else {
    const isPlainMove = report.report_kind === "move";
    titleEl.textContent = "전송 결과 리포트";
    if (colResultEl) colResultEl.textContent = "전송 / 반영 결과";
    if (report.skipped_count === totalItems) {
      subEl.textContent = `충돌로 ${report.skipped_count}개 건너뜀 · 기존 도착 파일 유지 · 새로 전송한 항목이 없습니다.`;
    } else if (isPlainMove) {
      subEl.textContent = onlyDirs
        ? `총 ${totalDirs}개 폴더의 일반 이동 결과입니다. (해시 검증 없음)`
        : `총 ${totalFiles}개 파일${totalDirs > 0 ? ` · 폴더 ${totalDirs}개` : ""}의 일반 이동 결과입니다. (해시 검증 없음)`;
    } else if (report.cloud_delayed_count > 0) {
      subEl.textContent = `총 ${totalItems}개 중 ${report.completed_count + dirCompleted}개 반영 완료 · ${report.cloud_delayed_count}개는 로컬 쓰기 완료 후 클라우드 반영 확인 대기 중입니다.`;
    } else if (onlyDirs) {
      subEl.textContent = `총 ${totalDirs}개 빈 폴더가 도착지에 생성되었습니다. (원본 유지)`;
    } else {
      subEl.textContent = `총 ${totalFiles}개 파일${totalDirs > 0 ? ` · 폴더 ${totalDirs}개` : ""}의 복사 결과입니다. (원본 유지 · 해시 검증 없음)`;
    }
    algoEl.textContent = isPlainMove
      ? "전송 방식: 일반 이동 (해시 검증 없음)"
      : "전송 방식: 일반 복사 (원본 유지 · 해시 검증 없음)";
    if (report.evict_kept_local_count > 0) {
      footEl.textContent = `로컬 사본 유지 ${report.evict_kept_local_count}건 — 필요 시 Finder에서 '공간 확보'를 사용해 주세요.`;
    } else if (report.cloud_confirmed_count > 0) {
      footEl.textContent = "클라우드 반영 확인 후 Mac 로컬 사본을 안전하게 비웠습니다.";
    } else if (isPlainMove) {
      footEl.textContent = "동일 드라이브 이동 또는 무결성 검증 비활성 상태로 이동했습니다.";
    } else {
      footEl.textContent = "복사 모드에서는 출발지 원본을 변경하거나 삭제하지 않습니다. (해시 검증 없음)";
    }
    if (tabBtns[1]) tabBtns[1].textContent = `전송 완료 (${okItems.length})`;
    if (tabBtns[2]) tabBtns[2].textContent = `지연/건너뜀 (${attnItems.length})`;
  }

  // #14: 보호/주의 항목 재선택 버튼 표시 제어
  if (retryBtn) {
    const canRetry = attnItems.length > 0 && lastReportSrcSide !== null;
    retryBtn.classList.toggle("hidden", !canRetry);
    if (canRetry) {
      retryBtn.textContent = `주의 항목 ${attnItems.length}개 다시 선택`;
    }
  }

  const grid = document.getElementById("report-summary-grid");
  const kpis = isVerifiedMove
    ? [
        onlyDirs
          ? { cls: "", label: "전체 대상 폴더", val: `${totalDirs}개`, sub: "파일 0개 · 0 B" }
          : totalDirs > 0
            ? { cls: "", label: "전체 대상", val: `파일 ${totalFiles} · 폴더 ${totalDirs}`, sub: formatBytes(report.total_bytes) }
            : { cls: "", label: "전체 대상 파일", val: `${totalFiles}개`, sub: formatBytes(report.total_bytes) },
        onlyDirs
          ? { cls: dirCompleted === totalDirs ? "ok" : "", label: "도착 폴더 확인", val: `${dirCompleted}개`, sub: "파일 검증 대상 없음" }
          : { cls: report.verified_count === totalFiles && totalFiles > 0 ? "ok" : "", label: "무결성 검증 통과", val: `${report.verified_count}개`, sub: `해시 ${report.hash_verified_count} · 크기 ${report.size_verified_count}` },
        onlyDirs
          ? { cls: dirDeleted > 0 ? "ok" : "", label: "원본 빈 폴더 정리", val: `${dirDeleted}개`, sub: "도착 확인 후 정리" }
          : totalDirs > 0
            ? { cls: report.deleted_count + dirDeleted > 0 ? "ok" : "", label: "원본 안전 삭제", val: `파일 ${report.deleted_count} · 폴더 ${dirDeleted}`, sub: "검증 통과 후 삭제" }
            : { cls: report.deleted_count > 0 ? "ok" : "", label: "원본 안전 삭제", val: `${report.deleted_count}개`, sub: "검증 통과 후 삭제" },
        {
          cls: report.protected_count > 0 ? "warn" : "",
          label: "원본 안전 보존",
          val: `${report.protected_count}개`,
          sub: report.protected_count > 0 ? "검증·동기화 미확정 보호됨" : "누락·실패 없음",
        },
      ]
    : [
        onlyDirs
          ? { cls: "", label: "전체 대상 폴더", val: `${totalDirs}개`, sub: "파일 0개 · 0 B" }
          : totalDirs > 0
            ? { cls: "", label: "전체 대상", val: `파일 ${totalFiles} · 폴더 ${totalDirs}`, sub: formatBytes(report.total_bytes) }
            : { cls: "", label: "전체 대상", val: `${totalFiles}개`, sub: formatBytes(report.total_bytes) },
        {
          cls: report.completed_count + dirCompleted > 0 ? "ok" : "",
          label: report.cloud_confirmed_count > 0 ? "전송·반영 완료" : "전송 완료",
          val: `${report.completed_count + dirCompleted}개`,
          sub: report.cloud_confirmed_count > 0 ? `클라우드 반영 확인 ${report.cloud_confirmed_count}건` : "원본 유지 · 해시 검증 없음",
        },
        {
          cls: report.cloud_delayed_count > 0 ? "warn" : "",
          label: "반영 확인 지연",
          val: `${report.cloud_delayed_count}개`,
          sub: report.cloud_delayed_count > 0 ? "로컬 쓰기 완료 · 동기화 대기" : "지연 없음",
        },
        {
          cls: report.skipped_count > 0 ? "warn" : "",
          label: "충돌 건너뜀",
          val: `${report.skipped_count}개`,
          sub: report.skipped_count > 0 ? "기존 도착 파일 유지" : "건너뜀 없음",
        },
      ];

  const gridFrag = document.createDocumentFragment();
  kpis.forEach((k) => {
    const card = createEl("div", `report-kpi ${k.cls}`.trim());
    card.append(
      createEl("span", "kpi-label", k.label),
      createEl("strong", "kpi-value", k.val),
      createEl("span", "kpi-sub", k.sub)
    );
    gridFrag.appendChild(card);
  });
  grid.replaceChildren(gridFrag);

  const body = document.getElementById("report-table-body");
  const filtered =
    reportFilter === "verified" ? okItems : reportFilter === "protected" ? attnItems : allItems;

  if (filtered.length === 0) {
    const empty = createEl("div", "pane-placeholder");
    empty.appendChild(createEl("span", "", "해당 조건의 항목이 없습니다."));
    body.replaceChildren(empty);
    return;
  }

  const frag = document.createDocumentFragment();
  filtered.forEach((it) => {
    const row = createEl("div", "report-row");

    // #14: 경로 텍스트 복사 가능 + 원클릭 복사 버튼 + 주의/오류 사유 인라인 표시
    const pathCell = createEl("div", "report-path-cell");
    const pathTop = createEl("div", "report-path-top");
    const pathEl = createEl("span", "report-path", it.dst_rel);
    pathEl.title = `출발지: ${it.src_rel}\n도착지: ${it.dst_rel}\n상세: ${it.note || "-"}`;
    const copyBtn = createEl("button", "btn-copy-path", "복사");
    copyBtn.type = "button";
    copyBtn.title = "도착 파일 경로 복사";
    copyBtn.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(it.dst_rel);
        showToast("경로를 복사했습니다.", "ok", { inModal: true });
      } catch (_) {
        showToast("경로 복사에 실패했습니다.", "err", { inModal: true });
      }
    });
    pathTop.append(pathEl, copyBtn);
    pathCell.appendChild(pathTop);

    const isAttn =
      it.source_action === "protected" ||
      it.cloud_sync_state === "error" ||
      it.cloud_sync_state === "delayed" ||
      it.cloud_sync_state === "unsupported" ||
      (isVerifiedMove && !it.verified && !it.is_dir) ||
      it.skipped;
    if (isAttn && it.note) {
      pathCell.appendChild(createEl("span", "report-note-sub", `사유: ${it.note}`));
    }

    const sizeEl = createEl("span", "r-right", it.is_dir ? "폴더" : it.size >= 0 ? formatBytes(it.size) : "-");
    let methodCls = "kept";
    if (it.cloud_sync_state === "error" || (isVerifiedMove && !it.verified && !it.is_dir)) {
      methodCls = "fail";
    } else if (it.skipped || it.cloud_sync_state === "delayed" || it.cloud_sync_state === "unsupported") {
      methodCls = "protected";
    }
    const methodEl = createEl("span", `r-badge ${methodCls}`, it.method);
    methodEl.title = it.note || "";

    const hashEl = createEl("span", "r-hash r-hash-col", !it.is_dir && it.hash_short ? `${it.hash_short}…` : "-");

    const srcWrap = createEl("div", "r-center");
    let srcLabel = it.skipped ? "건너뜀" : "복사 유지";
    let srcCls = it.skipped ? "protected" : "kept";
    if (it.source_action === "deleted") {
      srcLabel = it.is_dir ? "빈 폴더 정리" : "안전 삭제";
      srcCls = "deleted";
    } else if (it.source_action === "protected") {
      srcLabel = "원본 보존";
      srcCls = "protected";
    }
    const srcBadge = createEl("span", `r-badge ${srcCls}`, srcLabel);
    srcBadge.title = it.note || "";
    srcWrap.appendChild(srcBadge);

    row.append(pathCell, sizeEl, methodEl, hashEl, srcWrap);
    frag.appendChild(row);
  });
  body.replaceChildren(frag);
}

function openReportModal() {
  if (!lastTransferReport) return;
  renderReportModal(lastTransferReport);
  document.getElementById("report-backdrop").classList.remove("hidden");
}

function closeReportModal() {
  document.getElementById("report-backdrop").classList.add("hidden");
}

// #14: 보호/주의 항목만 출발지 패널에 자동 재선택해 바로 재시도 가능
function reselectReportAttentionItems() {
  if (!lastTransferReport || !lastReportSrcSide) return;
  const attn = getReportAttentionItems(lastTransferReport);
  if (attn.length === 0) return;
  const pane = lastReportSrcSide === "left" ? leftPane : rightPane;
  if (!pane) return;

  const basePrefix = lastReportSrcPath ? `${lastReportSrcPath}/` : "";
  const candidateRelPaths = new Set();
  attn.forEach((it) => {
    const srcRel = String(it.src_rel || "");
    if (!srcRel) return;
    candidateRelPaths.add(srcRel);
    // 하위 파일인 경우 현재 폴더 직속 상위 폴더 선택
    if (basePrefix && srcRel.startsWith(basePrefix)) {
      const rest = srcRel.slice(basePrefix.length);
      const topSeg = rest.split("/")[0];
      if (topSeg) candidateRelPaths.add(`${basePrefix}${topSeg}`);
    } else if (!basePrefix) {
      const topSeg = srcRel.split("/")[0];
      if (topSeg) candidateRelPaths.add(topSeg);
    }
  });

  pane.selectedPaths.clear();
  let matched = 0;
  pane.entries.forEach((e) => {
    if (candidateRelPaths.has(e.rel_path)) {
      pane.selectedPaths.add(e.rel_path);
      matched += 1;
    }
  });
  closeReportModal();
  if (matched > 0) {
    lastActivePaneSide = pane.side;
    clearOppositePaneSelection(pane.side);
    pane.syncRowSelectionUI();
    showToast(`주의 항목 ${matched}개를 출발지 목록에서 다시 선택했습니다.`, "ok");
  } else {
    showToast("출발지 현재 폴더에서 일치하는 주의 항목을 찾지 못했습니다.", "warn");
  }
}

function getSelectedModes() {
  return {
    gdrive: modeEls.gdrive.value,
    onedrive: modeEls.onedrive.value,
    icloud: modeEls.icloud.value,
  };
}

function updateSafetyBadge() {
  const badge = document.getElementById("safety-badge");
  const textEl = document.getElementById("safety-badge-text");
  if (!badge || !textEl) return;

  const leftEp = leftPane.currentEndpoint;
  const rightEp = rightPane.currentEndpoint;
  const lCount = leftPane.getSelectedItems().length;
  const rCount = rightPane.getSelectedItems().length;

  if (leftEp && rightEp && !leftEp.is_local_bridge && !rightEp.is_local_bridge) {
    badge.classList.remove("notice");
    textEl.textContent = "API 직접 전송 · 로컬 공간 미사용";
    badge.title = "양쪽 모두 클라우드 API(Mode A)로 직접 전송되어 Mac 저장 공간을 쓰지 않습니다.";
    return;
  }

  let activeDst = null;
  if (lCount > 0 && (rCount === 0 || lastActivePaneSide === "left")) {
    activeDst = rightEp;
  } else if (rCount > 0 && (lCount === 0 || lastActivePaneSide === "right")) {
    activeDst = leftEp;
  }

  if (activeDst) {
    if (!activeDst.is_local_bridge) {
      badge.classList.remove("notice");
      textEl.textContent = "API 도착 전송 · 로컬 쓰기 없음";
      badge.title = "도착지가 클라우드 API(Mode A)여서 도착지 클라우드 반영 대기가 필요하지 않습니다.";
      return;
    }
    if (activeDst.provider === "onedrive" || activeDst.provider === "gdrive") {
      badge.classList.add("notice");
      textEl.textContent = "서드파티 브리지 · 자동 비우기 시도(실패 시 로컬 유지)";
      badge.title =
        "도착지(OneDrive/Google Drive 로컬 브리지)는 클라우드 반영 확인 후 공식 API로 Mac 로컬 사본 비우기를 시도하며, macOS 정책으로 제한되면 로컬 사본을 안전하게 유지합니다.";
      return;
    }
    badge.classList.remove("notice");
    textEl.textContent = "클라우드 반영 확인 보호 활성";
    badge.title = "iCloud 로컬 브리지 도착 시 클라우드 서버 업로드가 확인된 뒤에만 Mac 로컬 사본 비우기·원본 삭제를 수행합니다.";
    return;
  }

  badge.classList.remove("notice");
  textEl.textContent = "전송할 파일을 선택하세요";
  badge.title = "파일 또는 폴더를 선택하면 도착지 방향에 맞는 보호 및 로컬 사본 비우기 정책이 표시됩니다.";
}

function shortDriveName(ep) {
  if (!ep) return "";
  if (ep.provider === "gdrive") return "Google";
  if (ep.provider === "onedrive") return "OneDrive";
  if (ep.provider === "icloud") return "iCloud";
  return ep.label;
}

function updateTransferRailButtons() {
  const hasBoth = Boolean(leftPane.currentEndpoint && rightPane.currentEndpoint);
  const lCount = leftPane.getSelectedItems().length;
  const rCount = rightPane.getSelectedItems().length;
  const leftHasSel = hasBoth && lCount > 0;
  const rightHasSel = hasBoth && rCount > 0;

  let allowL2R = leftHasSel;
  let allowR2L = rightHasSel;
  if (leftHasSel && rightHasSel) {
    allowL2R = lastActivePaneSide === "left";
    allowR2L = lastActivePaneSide === "right";
  }

  const lCopy = document.getElementById("btn-l2r-copy");
  const lMove = document.getElementById("btn-l2r-move");
  const rCopy = document.getElementById("btn-r2l-copy");
  const rMove = document.getElementById("btn-r2l-move");
  const lGroup = document.getElementById("rail-group-l2r");
  const rGroup = document.getElementById("rail-group-r2l");
  const dirHint = document.getElementById("rail-dir-hint");

  const busy = isTransferring || isPreflighting;
  lCopy.disabled = busy || !allowL2R;
  lMove.disabled = busy || !allowL2R;
  rCopy.disabled = busy || !allowR2L;
  rMove.disabled = busy || !allowR2L;

  if (lGroup) lGroup.classList.toggle("active-dir", !busy && allowL2R);
  if (rGroup) rGroup.classList.toggle("active-dir", !busy && allowR2L);

  if (dirHint) {
    if (!busy && allowL2R) {
      const dstShort = `${shortDriveName(rightPane.currentEndpoint)} ${rightPane.currentPath ? `/${rightPane.currentPath.split("/").pop()}` : "/루트"}`;
      dirHint.textContent = `${lCount}개 → ${dstShort}`;
      dirHint.title = `좌측 ${lCount}개 → ${rightPane.currentEndpoint.label} /${rightPane.currentPath || "(루트)"}`;
      dirHint.classList.remove("hidden");
    } else if (!busy && allowR2L) {
      const dstShort = `${shortDriveName(leftPane.currentEndpoint)} ${leftPane.currentPath ? `/${leftPane.currentPath.split("/").pop()}` : "/루트"}`;
      dirHint.textContent = `${rCount}개 → ${dstShort}`;
      dirHint.title = `우측 ${rCount}개 → ${leftPane.currentEndpoint.label} /${leftPane.currentPath || "(루트)"}`;
      dirHint.classList.remove("hidden");
    } else {
      dirHint.textContent = "";
      dirHint.classList.add("hidden");
    }
  }

  const lDst = rightPane.currentEndpoint ? `${rightPane.currentEndpoint.label} /${rightPane.currentPath || "(루트)"}` : "우측";
  const rDst = leftPane.currentEndpoint ? `${leftPane.currentEndpoint.label} /${leftPane.currentPath || "(루트)"}` : "좌측";

  lCopy.title = allowL2R ? `좌측 선택 항목을 '${lDst}'(으)로 복사` : "좌측 드라이브에서 복사할 항목을 먼저 선택해 주세요";
  lMove.title = allowL2R ? `좌측 선택 항목을 '${lDst}'(으)로 이동 (원본 정리 포함)` : "좌측 드라이브에서 이동할 항목을 먼저 선택해 주세요";
  rCopy.title = allowR2L ? `우측 선택 항목을 '${rDst}'(으)로 복사` : "우측 드라이브에서 복사할 항목을 먼저 선택해 주세요";
  rMove.title = allowR2L ? `우측 선택 항목을 '${rDst}'(으)로 이동 (원본 정리 포함)` : "우측 드라이브에서 이동할 항목을 먼저 선택해 주세요";
}

function updateModeActiveTags(endpoints) {
  ["gdrive", "onedrive", "icloud"].forEach((prov) => {
    const tagEl = document.getElementById(`mode-tag-${prov}`);
    if (!tagEl) return;
    const ep = endpoints.find((e) => e.provider === prov);
    tagEl.classList.remove("bridge", "none");
    if (!ep) {
      tagEl.textContent = "미연결";
      tagEl.classList.add("none");
    } else if (ep.is_local_bridge) {
      tagEl.textContent = "로컬 브리지";
      tagEl.classList.add("bridge");
    } else if (ep.label.includes("미설정")) {
      tagEl.textContent = "미설정";
      tagEl.classList.add("none");
    } else {
      tagEl.textContent = "API 직접";
    }
  });
}

function setTransferBusy(busy, routeParts = null) {
  isTransferring = busy;
  ["btn-wizard", "btn-rescan", "btn-mode-settings"].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.disabled = busy;
  });
  Object.values(modeEls).forEach((el) => (el.disabled = busy));
  document.getElementById("btn-cancel").disabled = !busy;
  progressFill.classList.toggle("active", busy);

  leftPane.setNavigationLocked(busy);
  rightPane.setNavigationLocked(busy);

  // #11: 출발지·도착지 분리 표시로 840×640에서도 도착지 경로 항상 가시
  const routePill = document.getElementById("transfer-route-pill");
  const routeSrcEl = document.getElementById("route-src-text");
  const routeDstEl = document.getElementById("route-dst-text");
  if (routePill && routeSrcEl && routeDstEl) {
    if (busy && routeParts) {
      routeSrcEl.textContent = routeParts.src;
      routeDstEl.textContent = routeParts.dst;
      routePill.title = `${routeParts.src} → ${routeParts.dst}`;
      routePill.classList.remove("hidden");
    } else if (!busy) {
      routeSrcEl.textContent = "";
      routeDstEl.textContent = "";
      routePill.classList.add("hidden");
    }
  }

  if (!busy) {
    updateProgressMetrics({});
    const speedEl = document.getElementById("ag-speed");
    if (speedEl) speedEl.classList.add("hidden");
  }
  updateTransferRailButtons();
  leftPane.updateSelectionSummary(true);
  rightPane.updateSelectionSummary(true);
}

// #5: 사전 폴더·충돌 스캔 중 명확한 로딩 피드백 표시
function setPreflightBusy(busy, triggerBtn = null, savedStatus = null) {
  isPreflighting = busy;
  updateTransferRailButtons();
  if (busy) {
    progressFill.classList.add("indeterminate");
    statusText.classList.remove("ok", "warn");
    statusText.textContent = "전송 전 폴더·충돌 확인 중...";
    if (triggerBtn) {
      triggerBtn.classList.add("is-loading");
      triggerBtn.dataset.origLabel = triggerBtn.querySelector("span")?.textContent || "";
      const sp = triggerBtn.querySelector("span");
      if (sp) sp.textContent = "확인…";
    }
  } else {
    progressFill.classList.remove("indeterminate");
    if (triggerBtn) {
      triggerBtn.classList.remove("is-loading");
      const sp = triggerBtn.querySelector("span");
      if (sp && triggerBtn.dataset.origLabel) sp.textContent = triggerBtn.dataset.origLabel;
    }
    if (savedStatus && !isTransferring) {
      statusText.textContent = savedStatus.text;
      statusText.className = savedStatus.cls;
    }
  }
}

async function reloadAllEndpoints(preferInitial = false, preservePathIfSame = false) {
  try {
    const endpoints = await invoke("get_endpoints", { modes: getSelectedModes() });
    updateModeActiveTags(endpoints);
    await Promise.all([
      leftPane.reloadEndpoints(endpoints, preferInitial ? "gdrive" : null, preservePathIfSame),
      rightPane.reloadEndpoints(endpoints, preferInitial ? "onedrive" : null, preservePathIfSame),
    ]);
    updateTransferRailButtons();
    await refreshAdaptiveGuardPreview();
  } catch (e) {
    showToast(`드라이브 목록 조회 오류: ${e}`, "err");
  }
}

function showTransferConfirmModal({ src, srcDir, dst, items, dstDir, moveMode, preflight }) {
  return new Promise((resolve) => {
    const backdrop = document.getElementById("transfer-confirm-backdrop");
    const badgeEl = document.getElementById("tc-mode-badge");
    const titleEl = document.getElementById("tc-title");
    const routeEl = document.getElementById("tc-route");
    const summaryEl = document.getElementById("tc-summary-line");
    const previewEl = document.getElementById("tc-items-preview");
    const rootWarnEl = document.getElementById("tc-root-warn");
    const moveWarnEl = document.getElementById("tc-move-warn");
    const evictNoticeEl = document.getElementById("tc-evict-notice");
    const icloudNoticeEl = document.getElementById("tc-icloud-notice");
    const conflictBoxEl = document.getElementById("tc-conflict-box");
    const conflictTitleEl = document.getElementById("tc-conflict-title");
    const conflictListEl = document.getElementById("tc-conflict-list");
    const skipLbl = document.getElementById("tc-opt-skip-label");
    const renameLbl = document.getElementById("tc-opt-rename-label");
    const overLbl = document.getElementById("tc-opt-overwrite-label");
    const confirmBtn = document.getElementById("tc-confirm");
    const cancelBtn = document.getElementById("tc-cancel");
    const closeX = document.getElementById("tc-close-x");

    badgeEl.textContent = moveMode ? "이동" : "복사";
    badgeEl.classList.toggle("move", moveMode);
    titleEl.textContent = moveMode ? "이동 시작 전 확인" : "복사 시작 전 확인";
    confirmBtn.textContent = moveMode ? "이동 시작" : "복사 시작";
    // #12: 이동 시작 버튼은 주황 강조색(.btn-move-solid), 복사는 파랑(.btn-primary)
    confirmBtn.classList.toggle("btn-move-solid", moveMode);
    confirmBtn.classList.toggle("btn-primary", !moveMode);

    const srcPathFull = `${src.label}  ${srcDir ? `/${srcDir}` : "/ (루트)"}`;
    const dstPathFull = `${dst.label}  ${dstDir ? `/${dstDir}` : "/ (루트)"}`;
    const srcRow = createEl("div", "tc-route-row");
    srcRow.append(createEl("span", "tc-route-tag", "출발"), createEl("span", "tc-route-path", srcPathFull));
    srcRow.title = srcPathFull;
    const dstRow = createEl("div", "tc-route-row");
    dstRow.append(createEl("span", "tc-route-tag", "도착"), createEl("span", "tc-route-path", dstPathFull));
    dstRow.title = dstPathFull;
    routeEl.replaceChildren(srcRow, dstRow);

    // #3: 도착 경로가 루트(/)인 경우 실수 방지 안내 표시
    if (rootWarnEl) {
      rootWarnEl.classList.toggle("hidden", Boolean(dstDir));
    }

    const previews = (preflight && preflight.item_previews) || [];
    const dirCount = items.filter((it) => it.is_dir).length;
    const fileCount = items.length - dirCount;
    const estFiles = preflight ? preflight.total_files_estimate : fileCount;
    const estBytes = preflight ? preflight.total_bytes_estimate : items.reduce((s, it) => s + (it.is_dir ? 0 : it.size), 0);
    const scanDone = preflight ? preflight.dir_scan_complete !== false : dirCount === 0;

    const sumParts = [];
    if (dirCount > 0) sumParts.push(`폴더 ${dirCount}개`);
    if (fileCount > 0) sumParts.push(`파일 ${fileCount}개`);
    const sizeSummary = scanDone
      ? `총 파일 ${estFiles}개 · ${formatBytes(estBytes)}`
      : `폴더 포함 · 상세 용량은 전송 시작 후 계산`;
    summaryEl.textContent = `선택 대상: ${sumParts.join(" + ")} (${sizeSummary})`;

    // #13 & #22: NFD→NFC 시각 동일 보정은 사유 배지로 명료화 + 7개 이상 전체 펼치기/접기 지원
    const listSource = previews.length > 0 ? previews : items.map((it) => ({
      name: it.name,
      fixed_name: null,
      fix_reason: null,
      is_dir: it.is_dir,
      size: it.size,
      dir_file_count: null,
      dir_total_bytes: null,
    }));

    let previewExpanded = false;
    const renderPreviewItems = () => {
      const pFrag = document.createDocumentFragment();
      const visibleList = previewExpanded ? listSource : listSource.slice(0, 6);
      visibleList.forEach((it) => {
        const line = createEl("div", "tc-item-line");
        const nameWrap = createEl("span", "tc-item-name");
        const iconText = it.is_dir ? "📁 " : "📄 ";
        if (it.fixed_name) {
          const visuallySame = String(it.name || "").normalize("NFC") === String(it.fixed_name).normalize("NFC");
          if (visuallySame) {
            nameWrap.append(
              document.createTextNode(`${iconText}${it.fixed_name}`),
              createEl("span", "tc-fix-pill", `✨ ${it.fix_reason || "NFD 자소 보정"}`)
            );
          } else {
            nameWrap.append(
              document.createTextNode(`${iconText}${it.name} → `),
              createEl("span", "tc-item-fix", it.fixed_name),
              it.fix_reason ? createEl("span", "tc-fix-pill", it.fix_reason) : document.createTextNode("")
            );
          }
          nameWrap.title = `원래 이름: ${it.name}\n도착 보정 이름: ${it.fixed_name} (${it.fix_reason || "한글 정규화"})`;
        } else {
          nameWrap.textContent = `${iconText}${it.name}`;
          nameWrap.title = it.name;
        }

        let metaText = "";
        if (it.is_dir) {
          metaText =
            it.dir_file_count !== null && it.dir_file_count !== undefined
              ? `폴더 · 파일 ${it.dir_file_count}개 (${formatBytes(it.dir_total_bytes || 0)})`
              : "폴더 · 용량 전송 시 계산";
        } else {
          metaText = formatBytes(it.size);
        }
        line.append(nameWrap, createEl("span", "tc-item-meta", metaText));
        pFrag.appendChild(line);
      });
      if (listSource.length > 6) {
        const moreBtn = createEl(
          "button",
          "tc-more-btn",
          previewExpanded ? "목록 접기 ▴" : `나머지 ${listSource.length - 6}개 항목 더 보기 ▾`
        );
        moreBtn.type = "button";
        moreBtn.addEventListener("click", () => {
          previewExpanded = !previewExpanded;
          renderPreviewItems();
        });
        pFrag.appendChild(moreBtn);
      }
      previewEl.replaceChildren(pFrag);
    };
    renderPreviewItems();

    moveWarnEl.classList.toggle("hidden", !moveMode);
    evictNoticeEl.classList.toggle("hidden", !(preflight && preflight.third_party_dst_evict_notice));
    if (preflight && preflight.icloud_dst_notice) {
      icloudNoticeEl.textContent =
        "iCloud 도착 전송: 클라우드 서버 반영이 확인된 뒤에만 Mac 로컬 사본을 비웁니다. 반영 확인이 지연되면 로컬 사본을 안전하게 유지합니다.";
      icloudNoticeEl.classList.remove("hidden");
    } else if (preflight && preflight.icloud_src_notice) {
      icloudNoticeEl.textContent =
        "iCloud 출발 전송: 클라우드에만 있던 파일을 읽은 경우에만 전송 후 임시 로컬 사본을 비웁니다. (이미 Mac에 받아 둔 파일은 기본 설정상 유지됩니다.)";
      icloudNoticeEl.classList.remove("hidden");
    } else {
      icloudNoticeEl.classList.add("hidden");
    }

    const conflictDetails = (preflight && preflight.conflict_details) || [];
    const conflicts = (preflight && preflight.conflicts) || [];
    const hasDirConflict = conflictDetails.some((c) => c.is_dir || c.existing_is_dir);
    const hasTypeMismatch = conflictDetails.some((c) => c.is_dir !== c.existing_is_dir);
    const skipRadio = backdrop.querySelector('input[name="tc-policy"][value="skip"]');
    const overRadio = backdrop.querySelector('input[name="tc-policy"][value="overwrite"]');
    if (skipRadio) skipRadio.checked = true;
    if (overRadio) overRadio.disabled = hasTypeMismatch;

    if (conflicts.length > 0) {
      conflictBoxEl.classList.remove("hidden");
      conflictTitleEl.textContent = `도착지에 같은 이름의 항목 ${conflicts.length}개가 이미 있습니다`;
      const frag = document.createDocumentFragment();
      if (conflictDetails.length > 0) {
        conflictDetails.forEach((c) => {
          const itemBox = createEl("div", "tc-conflict-item");
          const detailNote = c.is_dir !== c.existing_is_dir
            ? ` (형식 충돌: ${c.is_dir ? "폴더→기존 파일" : "파일→기존 폴더"} · 덮어쓰기 불가)`
            : c.is_dir && c.existing_is_dir
              ? c.overlapping_files > 0
                ? ` (폴더 · 내부 겹치는 파일 ${c.overlapping_files}개)`
                : " (동일 이름 폴더 존재)"
              : "";
          itemBox.appendChild(createEl("div", "tc-conflict-name", `• ${c.name}${detailNote}`));

          // #12: 파일 충돌 시 출발 vs 도착 크기·수정일 비교 표시
          if (!c.is_dir && !c.existing_is_dir) {
            const metaRow = createEl("div", "tc-conflict-meta");
            const srcSizeText = c.src_size !== null && c.src_size !== undefined ? formatBytes(c.src_size) : "-";
            const dstSizeText = c.dst_size !== null && c.dst_size !== undefined ? formatBytes(c.dst_size) : "-";
            const srcDateText = formatShortDate(c.src_mod_time);
            const dstDateText = formatShortDate(c.dst_mod_time);
            metaRow.append(
              createEl("span", "", `출발: ${srcSizeText}${srcDateText !== "-" ? ` (${srcDateText})` : ""}`),
              createEl("span", "", "vs"),
              createEl("span", "", `도착: ${dstSizeText}${dstDateText !== "-" ? ` (${dstDateText})` : ""}`)
            );
            const srcMs = parseIsoMs(c.src_mod_time);
            const dstMs = parseIsoMs(c.dst_mod_time);
            if (srcMs > 0 && dstMs > 0 && Math.abs(srcMs - dstMs) >= 60000) {
              const newer = srcMs > dstMs
                ? createEl("span", "tc-newer-tag", "출발이 더 최신")
                : createEl("span", "tc-newer-tag dst", "도착이 더 최신");
              metaRow.appendChild(newer);
            }
            itemBox.appendChild(metaRow);
          }
          frag.appendChild(itemBox);
        });
      } else {
        conflicts.forEach((name) => {
          const itemBox = createEl("div", "tc-conflict-item");
          itemBox.appendChild(createEl("div", "tc-conflict-name", `• ${name}`));
          frag.appendChild(itemBox);
        });
      }
      conflictListEl.replaceChildren(frag);

      if (hasTypeMismatch) {
        if (skipLbl) skipLbl.replaceChildren(createEl("strong", "", "건너뛰기"), document.createTextNode(" (기본 · 형식 충돌 항목 건너뛰고 기존 항목 유지)"));
        if (renameLbl) renameLbl.replaceChildren(createEl("strong", "", "이름 바꿔 저장"), document.createTextNode(" (예: 항목 (1)로 안전하게 분리 저장)"));
        if (overLbl) overLbl.replaceChildren(createEl("strong", "", "덮어쓰기 (선택 불가)"), document.createTextNode(" — 파일과 폴더가 서로 겹쳐 덮어쓸 수 없습니다"));
      } else if (hasDirConflict) {
        if (skipLbl) skipLbl.replaceChildren(createEl("strong", "", "건너뛰기"), document.createTextNode(" (기본 · 폴더 내 겹치는 기존 파일은 건너뛰고 새 파일만 추가)"));
        if (renameLbl) renameLbl.replaceChildren(createEl("strong", "", "이름 바꿔 저장"), document.createTextNode(" (예: 폴더 (1)로 별도 저장해 기존 폴더와 분리)"));
        if (overLbl) overLbl.replaceChildren(createEl("strong", "", "덮어쓰기"), document.createTextNode(" (기존 폴더 안 겹치는 파일만 대체 · 기존 고유 파일은 유지)"));
      } else {
        if (skipLbl) skipLbl.replaceChildren(createEl("strong", "", "건너뛰기"), document.createTextNode(" (기본 · 기존 파일 유지)"));
        if (renameLbl) renameLbl.replaceChildren(createEl("strong", "", "이름 바꿔 저장"), document.createTextNode(" (예: 파일 (1).txt)"));
        if (overLbl) overLbl.replaceChildren(createEl("strong", "", "덮어쓰기"), document.createTextNode(" (기존 도착지 파일 대체)"));
      }
    } else {
      conflictBoxEl.classList.add("hidden");
      conflictListEl.replaceChildren();
    }

    backdrop.classList.remove("hidden");
    const tcBody = backdrop.querySelector(".tc-body");
    if (tcBody) tcBody.scrollTop = 0;

    const cleanup = (confirmed) => {
      backdrop.classList.add("hidden");
      confirmBtn.removeEventListener("click", onConfirm);
      cancelBtn.removeEventListener("click", onCancel);
      closeX.removeEventListener("click", onCancel);
      backdrop.removeEventListener("click", onBackdrop);
      document.removeEventListener("keydown", onKey);
      const selectedRadio = backdrop.querySelector('input[name="tc-policy"]:checked');
      const conflictPolicy = selectedRadio ? selectedRadio.value : "skip";
      resolve({ confirmed, conflictPolicy });
    };
    const onConfirm = () => cleanup(true);
    const onCancel = () => cleanup(false);
    const onBackdrop = (ev) => {
      if (ev.target === backdrop) onCancel();
    };
    const onKey = (ev) => {
      if (ev.key === "Escape") {
        ev.stopPropagation();
        onCancel();
      }
    };

    confirmBtn.addEventListener("click", onConfirm);
    cancelBtn.addEventListener("click", onCancel);
    closeX.addEventListener("click", onCancel);
    backdrop.addEventListener("click", onBackdrop);
    document.addEventListener("keydown", onKey);
  });
}

async function startTransfer(srcPane, dstPane, moveMode, triggerBtn = null) {
  if (isTransferring || isPreflighting || isCleaningCancelRemnants) return;
  const rawItems = srcPane.getSelectedItems();
  if (rawItems.length === 0) {
    showToast("전송할 파일 또는 폴더를 먼저 선택해 주세요.", "warn");
    return;
  }
  const items = rawItems.map(({ name, rel_path, is_dir, size, mod_time }) => ({
    name,
    rel_path,
    is_dir,
    size,
    mod_time: mod_time || null,
  }));
  if (!srcPane.currentEndpoint || !dstPane.currentEndpoint) return;

  const capturedSrcEp = srcPane.currentEndpoint;
  const capturedDstEp = dstPane.currentEndpoint;
  const capturedSrcPath = srcPane.currentPath;
  const capturedDstPath = dstPane.currentPath;

  const isRouteStillMatching = () =>
    Boolean(
      srcPane.currentEndpoint &&
        dstPane.currentEndpoint &&
        srcPane.currentEndpoint.fs === capturedSrcEp.fs &&
        dstPane.currentEndpoint.fs === capturedDstEp.fs &&
        srcPane.currentPath === capturedSrcPath &&
        dstPane.currentPath === capturedDstPath
    );

  const fixKorean = document.getElementById("chk-fix-korean").checked;
  let preflight = {
    conflicts: [],
    conflict_details: [],
    item_previews: [],
    third_party_evict_notice: false,
    third_party_dst_evict_notice: false,
    icloud_bridge_notice: false,
    icloud_src_notice: false,
    icloud_dst_notice: false,
    total_items: items.length,
    total_files_estimate: items.length,
    total_bytes_estimate: 0,
    has_dirs: false,
    dir_scan_complete: true,
  };

  const savedStatus = { text: statusText.textContent, cls: statusText.className };
  setPreflightBusy(true, triggerBtn);
  try {
    preflight = await invoke("check_transfer_conflicts", {
      src: capturedSrcEp,
      dst: capturedDstEp,
      items,
      dstDir: capturedDstPath,
      fixKoreanFilenames: fixKorean,
    });
  } catch (e) {
    showToast(String(e), "err");
    setPreflightBusy(false, triggerBtn, savedStatus);
    return;
  }
  setPreflightBusy(false, triggerBtn, savedStatus);

  if (!isRouteStillMatching()) {
    showToast("전송 준비 중 화면 경로가 변경되어 전송을 취소했습니다. 경로를 확인해 주세요.", "warn");
    return;
  }

  const { confirmed, conflictPolicy } = await showTransferConfirmModal({
    src: capturedSrcEp,
    srcDir: capturedSrcPath,
    dst: capturedDstEp,
    items,
    dstDir: capturedDstPath,
    moveMode,
    preflight,
  });
  if (!confirmed) return;

  if (!isRouteStillMatching()) {
    showToast("전송 확인 중 화면 경로가 변경되어 전송을 시작하지 않았습니다.", "err");
    return;
  }

  const guard = {
    reserve_gb: 0.0,
    batch_gb: 0.0,
    force_evict_after_read: document.getElementById("chk-force-evict").checked,
    auto_fallback_mode_a: document.getElementById("chk-fallback").checked,
    fix_korean_filenames: fixKorean,
    verify_before_delete: document.getElementById("chk-verify-move").checked,
    auto_tune: true,
  };

  lastTransferReport = null;
  activeTransferSrcPane = srcPane;
  activeTransferSrcPath = capturedSrcPath;
  lastTransferProgressPct = 4;
  lastTransferProgressMsg = "전송 준비 중...";
  transferEstTotalBytes = preflight.total_bytes_estimate || 0;
  transferStartTime = Date.now();
  lastLiveSpeed = 0;
  lastLiveFileBytes = 0;
  lastLiveFileSize = 0;

  document.getElementById("btn-open-report").classList.add("hidden");
  statusText.classList.remove("warn", "ok");

  const routeParts = {
    src: `${shortDriveName(capturedSrcEp)} ${capturedSrcPath ? `/${capturedSrcPath}` : "/(루트)"}`,
    dst: `${shortDriveName(capturedDstEp)} ${capturedDstPath ? `/${capturedDstPath}` : "/(루트)"}`,
  };
  setTransferBusy(true, routeParts);
  const initialSkipped = [];
  if (!moveMode || !guard.verify_before_delete) {
    initialSkipped.push("verify", "commit");
  }
  if (!capturedDstEp.is_local_bridge) {
    initialSkipped.push("sync_gate");
  }
  updateStageStepper("copy", initialSkipped);
  progressFill.style.width = "4%";
  statusText.textContent = lastTransferProgressMsg;
  updateProgressMetrics({ pct: 4, doneBytes: 0, totalBytes: transferEstTotalBytes, speed: 0 });

  try {
    await invoke("start_transfer", {
      req: {
        src: capturedSrcEp,
        dst: capturedDstEp,
        items,
        dst_dir: capturedDstPath,
        move_mode: moveMode,
        guard,
        conflict_policy: conflictPolicy,
      },
    });
  } catch (e) {
    activeTransferSrcPane = null;
    setTransferBusy(false);
    updateStageStepper("idle");
    progressFill.style.width = "0%";
    statusText.textContent = "대기 중";
    showToast(String(e), "err");
  }
}

// #11: 실수 중단 방지를 위한 전송 취소 확인 모달
async function cancelTransfer() {
  if (!isTransferring) return;
  const ok = await showConfirm(
    "전송 취소 확인",
    "진행 중인 전송을 지금 중단할까요?\n취소 시 도착지에 일부 복사된 항목이 있다면 정리 여부를 이어서 확인할 수 있습니다.",
    {
      confirmText: "전송 중단",
      cancelText: "계속 전송",
      danger: true,
    }
  );
  if (!ok || !isTransferring) return;
  const cancelBtn = document.getElementById("btn-cancel");
  cancelBtn.disabled = true;
  statusText.textContent = "전송 취소 요청 중...";
  await invoke("cancel_transfer");
}

// ============================================================
// 클라우드 연결 마법사 (Setup Wizard)
// ============================================================
const wizardBackdrop = document.getElementById("wizard-backdrop");
const wizLog = document.getElementById("wiz-log");

function selectWizardTab(tabName) {
  if (!tabName) return;
  activeWizardTab = tabName;
  document.querySelectorAll("#wizard-backdrop .wiz-tab").forEach((b) => {
    b.classList.toggle("active", b.dataset.tab === tabName);
  });
  document.querySelectorAll("#wizard-backdrop .wiz-panel").forEach((p) => {
    p.classList.toggle("active", p.id === `wiz-panel-${tabName}`);
  });
  document.querySelectorAll("#wiz-dashboard .dash-card").forEach((card) => {
    card.classList.toggle("active-tab", card.dataset.tab === tabName);
  });
}

function setWizardBusy(busy) {
  wizardBusy = busy;
  [
    "wiz-btn-gdrive",
    "wiz-btn-onedrive",
    "wiz-btn-ic-api",
    "wiz-btn-test",
    "wiz-btn-write-test",
    "wiz-refresh",
  ].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.disabled = busy;
  });
  document.getElementById("wiz-btn-cancel").disabled = !busy;
}

async function refreshWizardDashboard() {
  try {
    const st = await invoke("wizard_get_status");
    wizardRemotes = new Set(st.remotes);

    // #18: Rclone 설정 파일 경로는 푸터 보조 캡션/툴팁으로 절제해 표시
    const cfgPathEl = document.getElementById("wizard-cfg-path");
    if (cfgPathEl) {
      cfgPathEl.textContent = `설정: ${st.config_path}`;
      cfgPathEl.title = `Rclone 설정 파일: ${st.config_path}`;
    }

    const providers = [
      { title: "Google Drive", prov: "gdrive", remote: "gdrive", list: st.bridges.gdrive || [] },
      { title: "OneDrive", prov: "onedrive", remote: "onedrive", list: st.bridges.onedrive || [] },
      { title: "iCloud Drive", prov: "icloud", remote: "iclouddrive", list: st.bridges.icloud || [] },
    ];

    const dash = document.getElementById("wiz-dashboard");
    const dashFrag = document.createDocumentFragment();
    providers.forEach((p) => {
      const hasApi = wizardRemotes.has(p.remote);
      const hasBridge = p.list.length > 0;
      const isConnected = hasApi || hasBridge;
      const bridgeNames = p.list.map((b) => b.name).join(", ");
      let autoLabel = "연결 필요";
      let autoNone = false;
      if (p.prov === "icloud") {
        if (hasBridge) autoLabel = "로컬 브리지";
        else if (hasApi) autoLabel = "API 연결";
        else autoNone = true;
      } else {
        if (hasApi) autoLabel = "API 연결";
        else if (hasBridge) autoLabel = "로컬 브리지";
        else autoNone = true;
      }

      // #18: 상태 카드 클릭 시 아래 해당 클라우드 탭 즉시 전환
      const card = createEl("button", `dash-card ${activeWizardTab === p.prov ? "active-tab" : ""}`);
      card.type = "button";
      card.dataset.tab = p.prov;
      card.title = `${p.title} 연결 설정 열기`;
      card.addEventListener("click", () => selectWizardTab(p.prov));

      const top = createEl("div", "dash-top");
      top.append(
        createEl("span", "dash-name", p.title),
        createEl("span", `dash-auto ${autoNone ? "none" : ""}`, autoLabel)
      );

      // #10: 이미 한 가지 방식으로 정상 연결된 경우 미사용 보조 모드는 경고(노랑) 대신 중립 회색 '미사용 (선택)' 표시
      const lineA = createEl("div", "dash-line");
      const badgeACls = hasApi ? "ok" : isConnected ? "muted" : "warn";
      const badgeAText = hasApi ? `연결됨 (${p.remote}:)` : isConnected ? "미사용 (선택)" : "미연결";
      lineA.append(
        createEl("span", "", "API 연결"),
        createEl("span", `dash-badge ${badgeACls}`, badgeAText)
      );

      const lineB = createEl("div", "dash-line");
      const badgeBCls = hasBridge ? "ok" : isConnected ? "muted" : "warn";
      const shortBridgeText = hasBridge
        ? p.list.length > 1
          ? `${p.list.length}개 연결됨`
          : "연결됨"
        : isConnected
          ? "미사용 (선택)"
          : "미감지";
      const badgeB = createEl("span", `dash-badge ${badgeBCls}`, shortBridgeText);
      badgeB.title = bridgeNames || (isConnected ? "현재 API 방식으로 연결되어 있어 설치하지 않아도 됩니다." : "로컬 브리지 미감지");
      lineB.append(createEl("span", "", "로컬 브리지"), badgeB);

      card.append(top, lineA, lineB);
      dashFrag.appendChild(card);
    });
    dash.replaceChildren(dashFrag);

    const gdList = st.bridges.gdrive || [];
    const gdEl = document.getElementById("wiz-gd-bridge-info");
    if (gdList.length > 0) {
      gdEl.replaceChildren(
        document.createTextNode("Google Drive 로컬 브리지 감지됨: "),
        createEl("strong", "", gdList.map((b) => b.name).join(", "))
      );
    } else {
      gdEl.replaceChildren(
        createEl("code", "", "~/Library/CloudStorage/GoogleDrive-*"),
        document.createTextNode(" 경로가 감지되지 않았습니다. (위 API 연결을 사용 중이라면 설치하지 않아도 됩니다.)")
      );
    }

    const odList = st.bridges.onedrive || [];
    const odEl = document.getElementById("wiz-od-bridge-info");
    if (odList.length > 0) {
      const nodes = [document.createTextNode("OneDrive 로컬 브리지 감지됨:")];
      odList.forEach((b) => {
        nodes.push(
          document.createElement("br"),
          document.createTextNode("• "),
          createEl("strong", "", b.name),
          document.createTextNode(" ("),
          createEl("code", "", b.root),
          document.createTextNode(")")
        );
      });
      odEl.replaceChildren(...nodes);
    } else {
      odEl.replaceChildren(
        createEl("code", "", "~/Library/CloudStorage/OneDrive-*"),
        document.createTextNode(" 경로가 감지되지 않았습니다."),
        document.createElement("br"),
        document.createTextNode("OneDrive for Mac을 설치·로그인한 뒤 "),
        createEl("strong", "", "[다시 탐색]"),
        document.createTextNode("을 눌러주세요.")
      );
    }

    const icList = st.bridges.icloud || [];
    const icEl = document.getElementById("wiz-ic-bridge-info");
    if (icList.length > 0) {
      icEl.replaceChildren(
        document.createTextNode("iCloud Drive 로컬 브리지 감지됨: "),
        createEl("code", "", icList[0].root)
      );
    } else {
      icEl.replaceChildren(
        createEl("code", "", "~/Library/Mobile Documents/com~apple~CloudDocs"),
        document.createTextNode(" 경로를 찾을 수 없습니다. 시스템 설정에서 iCloud Drive를 켜 주세요.")
      );
    }
  } catch (e) {
    appendLogLine(wizLog, `⚠️ 대시보드 갱신 실패: ${e}`);
  }
}

async function openWizard() {
  wizardBackdrop.classList.remove("hidden");
  await refreshWizardDashboard();
}

async function closeWizard() {
  if (wizardBusy) {
    await invoke("wizard_cancel");
    setWizardBusy(false);
  }
  wizardBackdrop.classList.add("hidden");
  await reloadAllEndpoints(false, true);
}

async function connectGdrive() {
  if (wizardRemotes.has("gdrive")) {
    const ok = await showConfirm(
      "기존 연결 덮어쓰기",
      "이미 'gdrive:' (Google Drive) 리모트가 등록되어 있습니다.\n새 로그인으로 기존 설정을 덮어쓸까요?"
    );
    if (!ok) return;
  }
  const clientId = document.getElementById("wiz-gd-cid").value.trim();
  const clientSecret = document.getElementById("wiz-gd-csec").value.trim();
  if (Boolean(clientId) !== Boolean(clientSecret)) {
    showToast("개인 Client ID와 Client Secret은 둘 다 입력하거나 둘 다 비워 주세요.", "warn", { inModal: true });
    return;
  }
  setWizardBusy(true);
  try {
    await invoke("wizard_connect_gdrive", {
      clientId: clientId || null,
      clientSecret: clientSecret || null,
    });
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err", { inModal: true });
  }
}

async function connectOnedrive() {
  if (wizardRemotes.has("onedrive")) {
    const ok = await showConfirm(
      "기존 연결 덮어쓰기",
      "이미 'onedrive:' 리모트가 등록되어 있습니다.\n새 로그인으로 기존 설정을 덮어쓸까요?"
    );
    if (!ok) return;
  }
  setWizardBusy(true);
  try {
    await invoke("wizard_connect_onedrive");
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err", { inModal: true });
  }
}

async function startICloudApi() {
  const appleId = document.getElementById("wiz-ic-id").value.trim();
  const password = document.getElementById("wiz-ic-pw").value;
  if (!appleId || !password) {
    showToast("Apple ID와 비밀번호를 모두 입력해 주세요.", "warn", { inModal: true });
    return;
  }
  if (wizardRemotes.has("iclouddrive")) {
    const ok = await showConfirm(
      "기존 연결 덮어쓰기",
      "이미 'iclouddrive:' 리모트가 등록되어 있습니다.\n기존 설정을 덮어쓸까요?"
    );
    if (!ok) return;
  }

  setWizardBusy(true);
  try {
    const res = await invoke("wizard_icloud_step", {
      appleId,
      password,
      continueState: null,
      continueResult: null,
    });
    handleICloudStepResponse(res);
  } catch (e) {
    setWizardBusy(false);
    appendLogLine(wizLog, `❌ ${e}`);
    showToast(String(e), "err", { inModal: true });
  }
}

async function submitICloud2FA() {
  if (!icloudContinueState) return;
  const code = document.getElementById("wiz-ic-2fa-input").value.trim();
  setWizardBusy(true);
  try {
    const res = await invoke("wizard_icloud_step", {
      appleId: null,
      password: null,
      continueState: icloudContinueState,
      continueResult: code,
    });
    handleICloudStepResponse(res);
  } catch (e) {
    setWizardBusy(false);
    appendLogLine(wizLog, `❌ ${e}`);
    showToast(String(e), "err", { inModal: true });
  }
}

function handleICloudStepResponse(res) {
  setWizardBusy(false);
  if (res.done) {
    icloudContinueState = null;
    document.getElementById("wiz-ic-2fa-box").classList.add("hidden");
    document.getElementById("wiz-ic-pw").value = "";
    document.getElementById("wiz-ic-2fa-input").value = "";
    appendLogLine(wizLog, res.message);
    showToast(res.message, "ok", { inModal: true });
    refreshWizardDashboard();
  } else {
    icloudContinueState = res.state;
    const box = document.getElementById("wiz-ic-2fa-box");
    const help = document.getElementById("wiz-ic-2fa-help");
    const input = document.getElementById("wiz-ic-2fa-input");
    help.textContent = res.error ? `${res.error} — ${res.help_text}` : res.help_text;
    input.type = res.is_password ? "password" : "text";
    input.value = "";
    box.classList.remove("hidden");
    input.focus();
  }
}

async function runWizardTestAll() {
  setWizardBusy(true);
  try {
    await invoke("wizard_test_all");
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err", { inModal: true });
  }
}

async function runWizardWriteTest() {
  setWizardBusy(true);
  try {
    await invoke("wizard_test_write");
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err", { inModal: true });
  }
}

// ============================================================
// 이벤트 바인딩 & Tauri 이벤트 리스너
// ============================================================
function bindEvents() {
  Object.values(modeEls).forEach((el) => {
    el.addEventListener("change", () => reloadAllEndpoints(false, true));
  });

  document.getElementById("btn-rescan").addEventListener("click", () => reloadAllEndpoints(false, true));
  document.getElementById("btn-wizard").addEventListener("click", openWizard);

  const l2rCopyBtn = document.getElementById("btn-l2r-copy");
  const l2rMoveBtn = document.getElementById("btn-l2r-move");
  const r2lCopyBtn = document.getElementById("btn-r2l-copy");
  const r2lMoveBtn = document.getElementById("btn-r2l-move");
  l2rCopyBtn.addEventListener("click", () => startTransfer(leftPane, rightPane, false, l2rCopyBtn));
  l2rMoveBtn.addEventListener("click", () => startTransfer(leftPane, rightPane, true, l2rMoveBtn));
  r2lCopyBtn.addEventListener("click", () => startTransfer(rightPane, leftPane, false, r2lCopyBtn));
  r2lMoveBtn.addEventListener("click", () => startTransfer(rightPane, leftPane, true, r2lMoveBtn));
  document.getElementById("btn-cancel").addEventListener("click", cancelTransfer);

  // #16: 하단 로그 독 접기/펼치기 + 상단 경계 드래그 리사이즈
  const bottomDock = document.getElementById("bottom-dock");
  const toggleLogBtn = document.getElementById("btn-toggle-log");
  if (toggleLogBtn) {
    toggleLogBtn.addEventListener("click", () => {
      const collapsed = bottomDock.classList.contains("log-collapsed");
      setLogCollapsed(!collapsed);
    });
  }
  const resizeHandle = document.getElementById("dock-resize-handle");
  if (resizeHandle) {
    resizeHandle.addEventListener("pointerdown", (ev) => {
      ev.preventDefault();
      const startY = ev.clientY;
      if (bottomDock.classList.contains("log-collapsed")) {
        setLogCollapsed(false);
      }
      const startH = logConsole.getBoundingClientRect().height || 106;
      bottomDock.classList.add("is-resizing");
      const onMove = (moveEv) => {
        const dy = startY - moveEv.clientY;
        const nextH = Math.max(64, Math.min(280, startH + dy));
        logConsole.style.height = `${Math.round(nextH)}px`;
      };
      const onUp = () => {
        bottomDock.classList.remove("is-resizing");
        window.removeEventListener("pointermove", onMove);
        window.removeEventListener("pointerup", onUp);
      };
      window.addEventListener("pointermove", onMove);
      window.addEventListener("pointerup", onUp);
    });
  }

  document.getElementById("btn-copy-log").addEventListener("click", async () => {
    const text = Array.from(logConsole.querySelectorAll(".log-line"))
      .map((el) => el.textContent || "")
      .join("\n");
    if (!text.trim()) {
      showToast("복사할 로그가 없습니다.", "info");
      return;
    }
    try {
      await navigator.clipboard.writeText(text);
      showToast("전체 로그를 클립보드에 복사했습니다.", "ok");
    } catch (_) {
      showToast("클립보드 복사에 실패했습니다.", "err");
    }
  });
  document.getElementById("btn-clear-log").addEventListener("click", () => {
    logConsole.innerHTML = "";
    unreadLogCount = 0;
    updateLogToggleUI();
  });

  // #10: 연결 방식 설정 드로어 열기/닫기
  const modeBtn = document.getElementById("btn-mode-settings");
  const modeDrawer = document.getElementById("mode-drawer");
  const closeModeDrawer = () => {
    if (modeDrawer && !modeDrawer.classList.contains("hidden")) {
      modeDrawer.classList.add("hidden");
      if (modeBtn) modeBtn.setAttribute("aria-expanded", "false");
    }
  };
  if (modeBtn && modeDrawer) {
    modeBtn.addEventListener("click", () => {
      const willOpen = modeDrawer.classList.contains("hidden");
      modeDrawer.classList.toggle("hidden", !willOpen);
      modeBtn.setAttribute("aria-expanded", willOpen ? "true" : "false");
    });
  }
  const closeModeBtn = document.getElementById("btn-close-mode-drawer");
  if (closeModeBtn) closeModeBtn.addEventListener("click", closeModeDrawer);

  // #7: 추가 옵션 인라인 드로어는 바깥 클릭으로 닫지 않아 파일 목록 54px 점프 원천 차단
  // (토글 버튼, ✕ 닫기 버튼, Esc 키로만 명시적 제어)
  const moreBtn = document.getElementById("btn-more-options");
  const morePop = document.getElementById("more-options-popover");
  const closeMorePopover = () => {
    if (morePop && !morePop.classList.contains("hidden")) {
      morePop.classList.add("hidden");
      moreBtn.setAttribute("aria-expanded", "false");
    }
  };
  moreBtn.addEventListener("click", () => {
    const willOpen = morePop.classList.contains("hidden");
    if (willOpen) {
      morePop.classList.remove("hidden");
      moreBtn.setAttribute("aria-expanded", "true");
    } else {
      closeMorePopover();
    }
  });
  const closeMoreBtn = document.getElementById("btn-close-more-options");
  if (closeMoreBtn) closeMoreBtn.addEventListener("click", closeMorePopover);

  // 브레드크럼 상위 폴더 메뉴 바깥 클릭 시 닫기
  document.addEventListener("click", () => closeCrumbMenu());

  // #6: 전역 키보드 탐색 & macOS 표준 단축키 + 모달 Esc 닫기
  document.addEventListener("keydown", (ev) => {
    const targetTag = ev.target && ev.target.tagName ? ev.target.tagName.toLowerCase() : "";
    const isTypingInput = targetTag === "input" || targetTag === "textarea" || targetTag === "select";

    if (ev.key === "Escape") {
      if (crumbMenuEl && !crumbMenuEl.classList.contains("hidden")) {
        closeCrumbMenu();
        return;
      }
      // confirm / prompt / transfer-confirm 모달은 자체 keydown 리스너가 처리
      const subModalsOpen = [
        "confirm-backdrop",
        "prompt-backdrop",
        "transfer-confirm-backdrop",
      ].some((id) => !document.getElementById(id).classList.contains("hidden"));
      if (subModalsOpen) return;

      if (!document.getElementById("report-backdrop").classList.contains("hidden")) {
        closeReportModal();
        return;
      }
      if (!wizardBackdrop.classList.contains("hidden")) {
        if (wizardBusy) {
          showToast("진행 중인 연결 작업을 먼저 취소해 주세요.", "warn", { inModal: true });
        } else {
          closeWizard();
        }
        return;
      }
      if (modeDrawer && !modeDrawer.classList.contains("hidden")) {
        closeModeDrawer();
        return;
      }
      if (morePop && !morePop.classList.contains("hidden")) {
        closeMorePopover();
        return;
      }
      if (isTypingInput && (ev.target === leftPane.filterEl || ev.target === rightPane.filterEl)) {
        const pane = ev.target === leftPane.filterEl ? leftPane : rightPane;
        if (pane.filterEl.value) {
          pane.filterEl.value = "";
          pane.renderList();
        } else {
          pane.filterEl.blur();
        }
        return;
      }
      if (leftPane.selectedPaths.size > 0 || rightPane.selectedPaths.size > 0) {
        leftPane.clearSelectionQuiet();
        rightPane.clearSelectionQuiet();
      }
      return;
    }

    if (isBlockingModalOpen()) return;

    // ⌘F / Ctrl+F: 활성 패널 검색창 포커스
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "f") {
      ev.preventDefault();
      const pane = activeKeyboardPane || leftPane;
      if (pane && pane.filterEl && !isTransferring) {
        pane.filterEl.focus();
        pane.filterEl.select();
      }
      return;
    }

    if (isTypingInput) return;

    const pane = activeKeyboardPane || leftPane;
    if (!pane || isTransferring) return;

    // ⌘A / Ctrl+A: 현재 활성 패널 전체 선택
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "a") {
      ev.preventDefault();
      pane.selectAllVisible();
      return;
    }

    // ⌘↑ 또는 Backspace: 상위 폴더 이동
    if (((ev.metaKey || ev.ctrlKey) && ev.key === "ArrowUp") || ev.key === "Backspace") {
      if (pane.currentPath) {
        ev.preventDefault();
        pane.goUp();
      }
      return;
    }

    // ↑ / ↓: 행 포커스 이동 (Shift로 범위 선택 확장)
    if (ev.key === "ArrowDown") {
      ev.preventDefault();
      pane.moveKeyboardFocus(1, ev.shiftKey);
      return;
    }
    if (ev.key === "ArrowUp") {
      ev.preventDefault();
      pane.moveKeyboardFocus(-1, ev.shiftKey);
      return;
    }

    // Space: 포커스된 행 선택 토글 (버튼/체크박스에 직접 포커스된 경우 기본 동작 존중)
    if (ev.key === " " && targetTag !== "button") {
      ev.preventDefault();
      pane.toggleFocusedRowSelection();
      return;
    }

    // Enter: 포커스된 폴더 열기 또는 파일 선택 토글
    if (ev.key === "Enter" && targetTag !== "button") {
      if (pane.focusedIdx >= 0) {
        ev.preventDefault();
        pane.activateFocusedRow();
      }
    }
  });

  document.getElementById("chk-show-hidden").addEventListener("change", () => {
    if (isTransferring) return;
    leftPane.refreshQuiet();
    rightPane.refreshQuiet();
  });

  let focusRefreshTimer = null;
  const triggerExternalRefresh = () => {
    if (isTransferring || isPreflighting || isCleaningCancelRemnants || isBlockingModalOpen()) return;
    if (focusRefreshTimer) clearTimeout(focusRefreshTimer);
    focusRefreshTimer = setTimeout(() => {
      focusRefreshTimer = null;
      if (isTransferring || isPreflighting || isCleaningCancelRemnants || isBlockingModalOpen()) return;
      leftPane.refreshQuiet(true);
      rightPane.refreshQuiet(true);
    }, 300);
  };
  window.addEventListener("focus", triggerExternalRefresh);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") triggerExternalRefresh();
  });
  setInterval(() => {
    if (document.visibilityState !== "visible") return;
    if (isTransferring || isPreflighting || isCleaningCancelRemnants || wizardBusy || isBlockingModalOpen()) return;
    if (leftPane.currentEndpoint && leftPane.currentEndpoint.is_local_bridge) {
      leftPane.refreshQuiet(true);
    }
    if (rightPane.currentEndpoint && rightPane.currentEndpoint.is_local_bridge) {
      rightPane.refreshQuiet(true);
    }
  }, 3500);

  // 리포트 모달 이벤트 (#6 배경 클릭 닫기 + #14 주의 항목 재선택)
  const reportBackdrop = document.getElementById("report-backdrop");
  document.getElementById("btn-open-report").addEventListener("click", openReportModal);
  document.getElementById("report-close-x").addEventListener("click", closeReportModal);
  document.getElementById("report-close-btn").addEventListener("click", closeReportModal);
  reportBackdrop.addEventListener("click", (ev) => {
    if (ev.target === reportBackdrop) closeReportModal();
  });
  const reportRetryBtn = document.getElementById("report-retry-btn");
  if (reportRetryBtn) reportRetryBtn.addEventListener("click", reselectReportAttentionItems);

  document.querySelectorAll("#report-filter-tabs .wiz-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#report-filter-tabs .wiz-tab").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
      reportFilter = btn.dataset.rfilter || "all";
      renderReportModal(lastTransferReport);
    });
  });

  // 마법사 모달 이벤트 (#6 배경 클릭 닫기 + #18 카드↔탭 동기화)
  wizardBackdrop.addEventListener("click", (ev) => {
    if (ev.target === wizardBackdrop) {
      if (wizardBusy) {
        showToast("진행 중인 연결 작업을 먼저 취소해 주세요.", "warn", { inModal: true });
      } else {
        closeWizard();
      }
    }
  });
  document.querySelectorAll("#wizard-backdrop .wiz-tab").forEach((btn) => {
    btn.addEventListener("click", () => selectWizardTab(btn.dataset.tab));
  });

  document.getElementById("wiz-refresh").addEventListener("click", refreshWizardDashboard);
  document.getElementById("wiz-close-x").addEventListener("click", closeWizard);
  document.getElementById("wiz-btn-close").addEventListener("click", closeWizard);
  document.getElementById("wiz-btn-gdrive").addEventListener("click", connectGdrive);
  document.getElementById("wiz-btn-gd-guide").addEventListener("click", () =>
    invoke("open_external_url", { url: "https://rclone.org/drive/#making-your-own-client-id" })
  );
  document.getElementById("wiz-btn-onedrive").addEventListener("click", connectOnedrive);
  document.getElementById("wiz-btn-od-rescan").addEventListener("click", refreshWizardDashboard);
  document.getElementById("wiz-btn-od-finder").addEventListener("click", async () => {
    const st = await invoke("wizard_get_status");
    const first = (st.bridges.onedrive || [])[0];
    if (first) {
      await invoke("open_in_finder", { path: first.root });
    } else {
      showToast("OneDrive 로컬 브리지 폴더가 아직 없습니다. OneDrive 앱 로그인 후 다시 탐색해 주세요.", "warn", { inModal: true });
    }
  });
  document.getElementById("wiz-btn-od-dl").addEventListener("click", () =>
    invoke("open_external_url", { url: "https://www.microsoft.com/microsoft-365/onedrive/download" })
  );
  document.getElementById("wiz-btn-ic-settings").addEventListener("click", () =>
    invoke("open_icloud_settings")
  );
  document.getElementById("wiz-btn-ic-finder").addEventListener("click", async () => {
    const st = await invoke("wizard_get_status");
    const first = (st.bridges.icloud || [])[0];
    if (first) {
      await invoke("open_in_finder", { path: first.root });
    } else {
      showToast("iCloud Drive 폴더가 아직 활성화되지 않았습니다.", "warn", { inModal: true });
    }
  });
  document.getElementById("wiz-btn-ic-rescan").addEventListener("click", refreshWizardDashboard);
  document.getElementById("wiz-btn-ic-api").addEventListener("click", startICloudApi);
  document.getElementById("wiz-btn-ic-2fa-submit").addEventListener("click", submitICloud2FA);
  document.getElementById("wiz-btn-ic-2fa-cancel").addEventListener("click", () => {
    icloudContinueState = null;
    document.getElementById("wiz-ic-2fa-box").classList.add("hidden");
  });
  document.getElementById("wiz-btn-test").addEventListener("click", runWizardTestAll);
  document.getElementById("wiz-btn-write-test").addEventListener("click", runWizardWriteTest);
  document.getElementById("wiz-btn-cancel").addEventListener("click", async () => {
    appendLogLine(wizLog, "⏹ 작업 취소를 요청했습니다...");
    await invoke("wizard_cancel");
  });
}

async function setupListeners() {
  await listen("transfer-log", (ev) => {
    appendLogLine(logConsole, String(ev.payload));
  });

  await listen("transfer-progress", (ev) => {
    const { done, total, percent, message } = ev.payload;
    const pct =
      typeof percent === "number"
        ? Math.max(0, Math.min(99, Math.round(percent)))
        : total > 0
          ? Math.min(99, Math.round((done / total) * 100))
          : 0;
    lastTransferProgressPct = pct;
    lastTransferProgressMsg = message || "";
    progressFill.style.width = `${pct}%`;
    statusText.textContent = message;
    const estDone =
      transferEstTotalBytes > 0
        ? Math.round((transferEstTotalBytes * pct) / 100)
        : lastLiveFileBytes;
    updateProgressMetrics({
      pct,
      doneBytes: estDone,
      totalBytes: transferEstTotalBytes || lastLiveFileSize,
      speed: lastLiveSpeed,
    });
  });

  await listen("transfer-stage", (ev) => {
    const { stage, skipped_stages } = ev.payload || {};
    if (stage) updateStageStepper(stage, skipped_stages || []);
  });

  await listen("transfer-dst-updated", (ev) => {
    const { dst_fs, dst_dir } = ev.payload || {};
    [leftPane, rightPane].forEach((pane) => {
      if (
        pane.currentEndpoint &&
        pane.currentEndpoint.fs === dst_fs &&
        pane.currentPath === (dst_dir || "")
      ) {
        pane.scheduleQuietRefresh(400);
      }
    });
  });

  await listen("disk-guard-plan", (ev) => {
    if (ev.payload) renderAdaptiveGuardPlan(ev.payload);
  });

  await listen("delayed-sync-resolved", (ev) => {
    const { dst_fs, dst_dir, dst_rel, evicted } = ev.payload || {};
    [leftPane, rightPane].forEach((pane) => {
      if (
        pane.currentEndpoint &&
        pane.currentEndpoint.fs === dst_fs &&
        pane.currentPath === (dst_dir || "")
      ) {
        pane.scheduleQuietRefresh(200);
      }
    });
    if (lastTransferReport && Array.isArray(lastTransferReport.items)) {
      let changed = false;
      for (const it of lastTransferReport.items) {
        if (it.dst_rel === dst_rel && it.cloud_sync_state === "delayed") {
          it.cloud_sync_state = "confirmed";
          it.method = "클라우드 반영 확인 (해시 검증 없음)";
          it.kept_local_after_evict = !evicted;
          it.note = evicted
            ? "백그라운드 후속 확인 완료 및 로컬 캐시 비우기 완료"
            : "백그라운드 후속 확인 완료 · 로컬 사본 유지";
          lastTransferReport.cloud_delayed_count = Math.max(0, lastTransferReport.cloud_delayed_count - 1);
          lastTransferReport.cloud_confirmed_count += 1;
          lastTransferReport.completed_count += 1;
          if (evicted && lastTransferReport.evict_kept_local_count > 0) {
            lastTransferReport.evict_kept_local_count -= 1;
          }
          changed = true;
        }
      }
      if (changed) {
        updateReportTrigger(lastTransferReport);
        if (!document.getElementById("report-backdrop").classList.contains("hidden")) {
          renderReportModal(lastTransferReport);
        }
        if (!isTransferring && lastTransferReport.cloud_delayed_count === 0) {
          statusText.classList.remove("warn");
          statusText.classList.add("ok");
          statusText.textContent = "완료 · 모든 클라우드 반영 확인됨";
          updateStageStepper("done", ["verify", "commit"]);
        }
        showToast(`클라우드 반영 확인 완료: ${dst_rel}`, "ok");
      }
    }
  });

  await listen("transfer-finished", async (ev) => {
    const { ok, cancelled, move_mode, result_status, message, report, dst_endpoint, created_dst_paths, created_dst_dirs } = ev.payload;
    setTransferBusy(false);
    if (cancelled) {
      appendLogLine(logConsole, `⏹ ${message}`);
    } else if (!ok) {
      appendLogLine(logConsole, `⚠️ ${message}`);
    } else {
      appendLogLine(logConsole, message);
    }

    statusText.classList.remove("warn", "ok");
    const statusKind = result_status || (ok ? "ok" : cancelled ? "cancelled" : "failed");
    const finishedSrcPane = activeTransferSrcPane;
    const finishedSrcPath = activeTransferSrcPath;
    activeTransferSrcPane = null;
    lastTransferProgressPct = 0;
    lastTransferProgressMsg = "";
    lastLiveSpeed = 0;

    if (statusKind === "skipped_only") {
      progressFill.style.width = "0%";
      statusText.classList.add("warn");
      statusText.textContent = `건너뜀 완료 · 기존 파일 ${report ? report.skipped_count : 0}개 유지`;
    } else if (statusKind === "delayed") {
      progressFill.style.width = "100%";
      statusText.classList.add("warn");
      statusText.textContent = `완료 · 클라우드 반영 확인 지연 ${report ? report.cloud_delayed_count : 1}건 (원본 유지 · 해시 검증 없음)`;
    } else if (statusKind === "protected") {
      progressFill.style.width = "100%";
      statusText.classList.add("warn");
      statusText.textContent = `완료 · 원본 안전 보존 ${report ? report.protected_count : 1}건`;
    } else if (ok) {
      progressFill.style.width = "100%";
      statusText.classList.add("ok");
      if (report && report.report_kind === "verified_move") {
        statusText.textContent =
          report.total_files === 0 && (report.total_dirs || 0) > 0
            ? "완료 · 도착 폴더 생성 확인 후 원본 빈 폴더 정리"
            : "완료 · 해시/크기 검증 후 원본 정리 (상세 보기에서 확인)";
      } else if (!move_mode) {
        statusText.textContent = "완료 · 원본 유지 · 해시 검증 없음";
      } else {
        statusText.textContent = "완료 · 일반 이동 (해시 검증 없음)";
      }
    } else {
      statusText.classList.add("warn");
      const keptSel = finishedSrcPane ? finishedSrcPane.getSelectedItems().length : 0;
      if (cancelled) {
        statusText.textContent =
          keptSel > 0 ? `중단됨 · 재시도할 수 있도록 선택 ${keptSel}개 유지` : "중단됨";
      } else {
        statusText.textContent =
          keptSel > 0 ? `오류로 중단됨 · 선택 ${keptSel}개 유지` : "오류로 중단됨";
      }
    }

    if (report) {
      lastTransferReport = report;
      lastReportSrcSide = finishedSrcPane ? finishedSrcPane.side : null;
      lastReportSrcPath = finishedSrcPath;
      reportFilter = "all";
      document.querySelectorAll("#report-filter-tabs .wiz-tab").forEach((b) => {
        b.classList.toggle("active", b.dataset.rfilter === "all");
      });
      updateReportTrigger(report);
      // #8: 100% 정상 검증 이동 시 매번 강제 팝업으로 흐름을 끊지 않고, 보호/오류 등 주의 항목이 있을 때만 자동 열기
      const needsAttention =
        (report.protected_count || 0) > 0 || (report.cloud_error_count || 0) > 0;
      if (report.report_kind === "verified_move" && needsAttention && getReportTotalItems(report) > 0) {
        openReportModal();
      }
    }

    const toastKind = statusKind === "ok" ? "ok" : "warn";
    showToast(message, toastKind);
    await Promise.all([leftPane.refreshQuiet(), rightPane.refreshQuiet()]);
    if (ok && statusKind !== "protected" && finishedSrcPane) {
      finishedSrcPane.clearSelectionQuiet();
    }
    await refreshAdaptiveGuardPreview();
    // #8: 4.5초 자동 초기화(대기 중) 제거 — 사용자가 다음 전송을 시작할 때까지 최근 결과를 그대로 유지

    const cleanableFiles = Array.isArray(created_dst_paths) ? created_dst_paths : [];
    const cleanableDirs = Array.isArray(created_dst_dirs) ? created_dst_dirs : [];
    if (cancelled && dst_endpoint && (cleanableFiles.length > 0 || cleanableDirs.length > 0)) {
      isCleaningCancelRemnants = true;
      try {
        const previewLines = [
          ...cleanableFiles.map((c) => `• ${c.rel_path}`),
          ...cleanableDirs.map((d) => `• 📁 ${d}/ (새 빈 폴더)`),
        ];
        const names = previewLines.slice(0, 5).join("\n");
        const more = previewLines.length > 5 ? `\n… 외 ${previewLines.length - 5}개` : "";
        const note = move_mode
          ? "출발지 원본 파일은 안전하게 보존되었습니다.\n취소 전 도착지에 새로 생성된 아래 항목만 지울까요?"
          : "취소 전 도착지에 새로 생성된 아래 항목을 지울까요?";
        const shouldClean = await showConfirm(
          "도착지 잔여 항목 정리",
          `${note}\n\n${names}${more}`,
          {
            confirmText: "도착 항목 삭제",
            cancelText: "남겨 두기",
            danger: true,
          }
        );
        if (shouldClean) {
          try {
            const res = await invoke("cleanup_cancelled_dst_files", {
              dst: dst_endpoint,
              relPaths: cleanableFiles.map((c) => c.rel_path),
            });
            const deletedCnt = typeof res === "number" ? res : res.deleted || 0;
            const remaining = Array.isArray(res?.remaining) ? res.remaining : [];
            const removedDirs = Array.isArray(res?.removed_dirs) ? res.removed_dirs : [];
            if (removedDirs.length > 0) {
              appendLogLine(
                logConsole,
                `🧹 이번 전송에서 새로 만들어진 빈 도착 폴더 정리: ${removedDirs.join(", ")}`
              );
            }
            if (remaining.length > 0) {
              appendLogLine(
                logConsole,
                `⚠️ 도착지 잔여 파일 ${deletedCnt}개 삭제됨, ${remaining.length}개는 동기화 지연으로 남아 있습니다: ${remaining.join(", ")}`
              );
              showToast(`잔여 파일 ${remaining.length}개가 아직 남아 있습니다. 잠시 후 다시 확인해 주세요.`, "warn");
            } else if (deletedCnt > 0 || removedDirs.length > 0) {
              appendLogLine(
                logConsole,
                `🧹 취소된 도착지 잔여 항목 정리 완료 (파일 ${deletedCnt}개, 새 빈 폴더 ${removedDirs.length}개)`
              );
              showToast(`도착지 잔여 항목(파일 ${deletedCnt}개, 폴더 ${removedDirs.length}개)을 정리했습니다.`, "ok");
            }
            await Promise.all([leftPane.refreshQuiet(), rightPane.refreshQuiet()]);
          } catch (e) {
            appendLogLine(logConsole, `⚠️ 도착지 잔여 파일 정리 실패: ${e}`);
            showToast(`잔여 파일 정리 실패: ${e}`, "err");
          }
        }
      } finally {
        isCleaningCancelRemnants = false;
      }
    }
  });

  await listen("live-stats", (ev) => {
    const {
      free_bytes,
      transferring,
      active_copy,
      speed,
      current_name,
      percentage,
      file_bytes,
      file_size,
    } = ev.payload || {};
    if (free_bytes > 0) {
      ssdFreeText.textContent = `${(free_bytes / GB).toFixed(1)} GB`;
      if (!transferring) scheduleAdaptiveGuardPreview();
    }
    if (!transferring || !active_copy || !current_name || currentTransferStage !== "copy") {
      return;
    }
    const lockMsg =
      lastTransferProgressMsg.includes("반영 확인") ||
      lastTransferProgressMsg.includes("로컬 쓰기 완료") ||
      lastTransferProgressMsg.includes("검증");
    if (lockMsg) return;

    const computedPct =
      file_size > 0
        ? Math.min(100, Math.round((file_bytes / file_size) * 100))
        : Math.max(0, Math.min(100, Number(percentage || 0)));
    if (computedPct === 0 && (!speed || speed <= 0)) {
      return;
    }
    lastLiveSpeed = speed || 0;
    lastLiveFileBytes = file_bytes || 0;
    lastLiveFileSize = file_size || 0;

    const barPct = Math.max(lastTransferProgressPct, Math.min(99, computedPct));
    progressFill.style.width = `${barPct}%`;
    statusText.textContent = current_name;

    const estDone =
      transferEstTotalBytes > 0
        ? Math.max(file_bytes || 0, Math.round((transferEstTotalBytes * barPct) / 100))
        : file_bytes || 0;
    updateProgressMetrics({
      pct: barPct,
      doneBytes: estDone,
      totalBytes: transferEstTotalBytes || file_size || 0,
      speed: lastLiveSpeed,
    });
  });

  await listen("wizard-log", (ev) => {
    appendLogLine(wizLog, String(ev.payload));
  });

  await listen("wizard-finished", async (ev) => {
    const { ok, message } = ev.payload;
    setWizardBusy(false);
    appendLogLine(wizLog, message);
    showToast(message, ok ? "ok" : "warn", { inModal: true });
    await refreshWizardDashboard();
  });
}

async function bootstrap() {
  document.getElementById("chk-force-evict").checked = false;
  updateLogToggleUI();
  bindEvents();
  await setupListeners();

  try {
    const init = await invoke("get_initial_state");
    if (init.free_bytes > 0) {
      ssdFreeText.textContent = `${(init.free_bytes / GB).toFixed(1)} GB`;
    }
    await reloadAllEndpoints(true);
    if (init.open_setup_on_start) {
      await openWizard();
    }
  } catch (e) {
    showToast(`초기화 오류: ${e}`, "err");
  }
}

bootstrap();
