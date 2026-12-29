function hasVisibleApprovalCard(document, approvalSelectors, isVisible) {
    const controls = 'button,[role="button"]';
    const inlineCards = 'remy-confirmation-card-v2,gem-banner.remy-confirmation-card-v2';
    const cards = `dialog,mat-card,[role="dialog"],[role="alertdialog"],[data-test-id*="confirmation"],[data-test-id*="approval"],[data-test-id*="tool-call-card"],${inlineCards}`;
    const groups = 'mat-card-actions,[role="group"],[data-test-id*="actions"],.card-actions,.confirmation-actions,.approval-actions,.button-group,.button-row';
    const headings = 'h1,h2,h3,h4,h5,h6,[role="heading"],[data-test-id*="title"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"],user-query';
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const disabled = '[disabled],[aria-disabled="true"]';
    const broadRegion = 'html,body,main,model-response,[role="main"],[role="log"],[role="toolbar"]';
    const inInlineCard = el => !!el.closest(inlineCards) && !el.closest('user-query');
    const visible = el => el && isVisible(el) && !el.closest(hidden) && (!el.closest(prose) || inInlineCard(el));
    const enabledControl = el => !el.disabled && !el.closest(disabled);
    const label = text => (text || '').normalize('NFKC').replace(/[‘’]/g, "'")
        .trim().replace(/\s+/g, ' ').replace(/[.!?:。！？：]+$/u, '').toLowerCase();
    const waits = /^(?:waiting for your input|(?:正在)?等待(?:(?:你|您)(?:的)?|用户|使用者)?(?:输入|輸入|确认|確認|操作))$/u;
    const allow = /^(?:allow(?: once| this time)?|always allow|(?:始终|始終|总是|總是|仅|僅|只)?(?:允许|允許)(?:一次|这一次|這一次|此次|这次|這次)?)$/u;
    const deny = /^(?:don't allow|do not allow|deny|decline|reject|不(?:允许|允許)|拒[绝絕])$/u;

    function hasWaitingTitle(region) {
        if (waits.test(label(region.getAttribute('aria-label')))) return true;
        const titles = [...region.children, ...region.querySelectorAll(headings)];
        return titles.some(node => visible(node) && !node.matches(controls)
            && (node.children.length === 0 || node.matches(headings)) && waits.test(label(node.innerText)));
    }

    const byRegion = new Map();
    for (const control of document.querySelectorAll(controls)) {
        if (!visible(control) || !enabledControl(control)) continue;
        const labels = [control.innerText, control.getAttribute('aria-label')].map(label);
        const decision = labels.some(text => deny.test(text)) ? 2
            : labels.some(text => allow.test(text)) || approvalSelectors.some(q => control.matches(q)) ? 1 : 0;
        if (!decision) continue;
        const parent = control.parentElement;
        for (const region of [parent, parent?.closest(groups), parent?.closest(cards)]) {
            if (visible(region) && !region.matches(broadRegion)) {
                byRegion.set(region, (byRegion.get(region) || 0) | decision);
            }
        }
    }
    for (const [region, decisions] of byRegion) {
        if (decisions === 3 || hasWaitingTitle(region)) return true;
    }
    return Array.from(document.querySelectorAll(cards)).some(card => {
        if (!visible(card) || card.matches(controls) || !hasWaitingTitle(card)) return false;
        const cardControls = Array.from(card.querySelectorAll(controls)).filter(visible);
        return cardControls.length === 0 || cardControls.some(enabledControl);
    });
}

function inspectVisibleApprovalCard(document, approvalSelectors, isVisible) {
    const controls = 'button,[role="button"]';
    const inlineCards = 'remy-confirmation-card-v2,gem-banner.remy-confirmation-card-v2';
    const cards = `dialog,mat-card,[role="dialog"],[role="alertdialog"],[data-test-id*="confirmation"],[data-test-id*="approval"],[data-test-id*="tool-call-card"],${inlineCards}`;
    const groups = 'mat-card-actions,[role="group"],[data-test-id*="actions"],.card-actions,.confirmation-actions,.approval-actions,.button-group,.button-row';
    const headings = 'h1,h2,h3,h4,h5,h6,[role="heading"],[data-test-id*="title"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"],user-query';
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const disabled = '[disabled],[aria-disabled="true"]';
    const broadRegion = 'html,body,main,model-response,[role="main"],[role="log"],[role="toolbar"]';
    const inInlineCard = el => !!el.closest(inlineCards) && !el.closest('user-query');
    const visible = el => el && isVisible(el) && !el.closest(hidden) && (!el.closest(prose) || inInlineCard(el));
    const enabledControl = el => !el.disabled && !el.closest(disabled);
    const label = text => (text || '').normalize('NFKC').replace(/[‘’]/g, "'")
        .trim().replace(/\s+/g, ' ').replace(/[.!?:。！？：]+$/u, '').toLowerCase();
    const waits = /^(?:waiting for your input|(?:正在)?等待(?:(?:你|您)(?:的)?|用户|使用者)?(?:输入|輸入|确认|確認|操作))$/u;
    const allowOnce = /^(?:allow(?: once| this time)?|(?:仅|僅|只)?(?:允许|允許)(?:一次|这一次|這一次|此次|这次|這次)?)$/u;
    const alwaysAllow = /^(?:always allow|(?:始终|始終|总是|總是)(?:允许|允許))$/u;
    const deny = /^(?:don't allow|do not allow|deny|decline|reject|不(?:允许|允許)|拒[绝絕])$/u;

    function hasWaitingTitle(region) {
        if (waits.test(label(region.getAttribute('aria-label')))) return true;
        const titles = [...region.children, ...region.querySelectorAll(headings)];
        return titles.some(node => visible(node) && !node.matches(controls)
            && (node.children.length === 0 || node.matches(headings)) && waits.test(label(node.innerText)));
    }

    const byRegion = new Map();
    for (const control of document.querySelectorAll(controls)) {
        if (!visible(control) || !enabledControl(control)) continue;
        const labels = [control.innerText, control.getAttribute('aria-label')].map(label);
        const isDeny = labels.some(text => deny.test(text));
        const isAlwaysAllow = labels.some(text => alwaysAllow.test(text));
        const isAllowOnce = !isDeny && !isAlwaysAllow
            && (labels.some(text => allowOnce.test(text))
                || approvalSelectors.some(q => control.matches(q)));
        if (!isDeny && !isAllowOnce) continue;
        const bit = isDeny ? 2 : 1;
        const parent = control.parentElement;
        for (const region of [parent, parent?.closest(groups), parent?.closest(cards)]) {
            if (visible(region) && !region.matches(broadRegion)) {
                const entry = byRegion.get(region) || { decisions: 0, allowBtn: null };
                entry.decisions |= bit;
                if (isAllowOnce && !entry.allowBtn) {
                    entry.allowBtn = control;
                }
                byRegion.set(region, entry);
            }
        }
    }

    let matched = null;
    for (const [region, entry] of byRegion) {
        if (!entry.allowBtn) continue;
        if (entry.decisions === 3 || hasWaitingTitle(region)) {
            let textContainer = region.closest(cards) || region;
            if (textContainer === region && !/tool\s*:|工具\s*[:：]|gemlatch/i.test(textContainer.innerText || '')) {
                let cur = textContainer.parentElement;
                for (let d = 0; d < 4 && cur && !cur.matches(broadRegion); d++, cur = cur.parentElement) {
                    if (/tool\s*:|工具\s*[:：]|gemlatch/i.test(cur.innerText || '')) {
                        textContainer = cur;
                        break;
                    }
                }
            }
            matched = { textContainer, allowBtn: entry.allowBtn };
        }
    }
    if (!matched) {
        return { found: false };
    }
    const rect = matched.allowBtn.getBoundingClientRect();
    const hasCoords = rect.width > 0 && rect.height > 0;
    return {
        found: true,
        card_text: String(matched.textContainer.innerText || matched.textContainer.textContent || '').trim().slice(0, 2000),
        x: hasCoords ? rect.left + rect.width / 2 : null,
        y: hasCoords ? rect.top + rect.height / 2 : null,
    };
}

function replyFingerprint(text) {
    let hash = 0x811c9dc5;
    for (let i = 0; i < text.length; i++) {
        hash = Math.imul(hash ^ text.charCodeAt(i), 0x01000193);
    }
    return hash >>> 0;
}

function detectConnectingApp(document, isVisible) {
    const turns = 'model-response,[data-test-id*="model-response"]';
    const excluded = 'user-query,[data-test-id="user-query"],input-area-v2,.input-area-container,[contenteditable="true"],code,pre,textarea,[hidden],[aria-hidden="true"],[inert],bard-sidenav,side-navigation-content,nav,[role="navigation"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"]';
    const statusContainers = 'tool-use,extension-processing,model-thoughts,thinking-process,[role="status"],[data-test-id*="tool"],[data-test-id*="status"],[data-test-id*="connect"],.tool-call,.processing-state,.status-text';
    const connectRe = /^(?:[a-z][a-z0-9_]*\s+)?(?:connecting to|(?:正在)?(?:连接|連線)(?:到|至)?)\s+@?([a-z0-9\p{Script=Han}][\w .+-]{0,62}?)(?:\s*(?:\.{1,3}|…))?$/iu;

    let scope = document;
    if (typeof document?.querySelectorAll === 'function') {
        const allTurns = Array.from(document.querySelectorAll(turns))
            .filter(el => el && !el.closest?.(excluded));
        if (allTurns.length > 0) {
            scope = allTurns.at(-1);
        }
    }

    let matchedApp = null;
    const visit = (el, isRoot) => {
        if (!el || typeof el !== 'object') return;
        if (!isRoot) {
            if (typeof el.matches === 'function' && el.matches(excluded)) return;
            if (typeof el.closest === 'function' && el.closest(excluded)) return;
            const inProse = typeof el.closest === 'function' && el.closest(prose);
            const inStatus = typeof el.closest === 'function' && el.closest(statusContainers);
            if ((!inProse || inStatus) && isVisible(el)) {
                const rawValues = [
                    el.innerText,
                    typeof el.getAttribute === 'function' ? el.getAttribute('aria-label') : null,
                ];
                for (const raw of rawValues) {
                    if (!raw) continue;
                    const cleaned = String(raw)
                        .normalize('NFKC')
                        .replace(/\p{Cf}/gu, '')
                        .replace(/\s+/g, ' ')
                        .trim();
                    if (!cleaned || cleaned.length > 96) continue;
                    const m = connectRe.exec(cleaned);
                    if (m && m[1]) {
                        matchedApp = m[1].trim();
                    }
                }
            }
        }
        for (const child of Array.from(el.children || [])) {
            visit(child, false);
        }
    };
    visit(scope, scope === document);
    return matchedApp;
}

function readReplyText(node) {
    const rendered = String(node?.innerText || '');
    const content = String(node?.textContent || '');
    if (!rendered.trim()) return content;
    for (const match of content.matchAll(/\[\[\[GL_RESULT_([a-zA-Z0-9_-]+)\]\]\]/g)) {
        const close = '[[[END_GL_RESULT_' + match[1] + ']]]';
        if (content.indexOf(close, match.index + match[0].length) >= 0 && !rendered.includes(close)) return content;
    }
    return rendered;
}

function collectReplyNodes(document, selectors) {
    for (const selector of selectors || []) {
        const nodes = Array.from(document.querySelectorAll(selector))
            .filter(node => !!node && typeof node === 'object' && node.nodeType === 1);
        if (nodes.length) return nodes;
    }
    return [];
}

function modelControlText(element) {
    const children = element.childNodes || element.children;
    const text = children?.length
        ? Array.from(children).map(child => child.nodeType === 3 ? child.textContent : modelControlText(child)).join(' ')
        : element.innerText || element.textContent || '';
    return String(text).normalize('NFKC').replace(/\s+/g, ' ').trim();
}

function currentWebModel(document, pickerSelectors, optionSelectors, isVisible) {
    for (const selector of pickerSelectors || []) {
        for (const picker of document.querySelectorAll(selector)) {
            if (!isVisible(picker)) continue;
            const aria = picker.getAttribute('aria-label') || '';
            const current = aria.match(/\bcurrently\s+(.+)$/i);
            if (current?.[1]?.trim()) return current[1].normalize('NFKC').replace(/\s+/g, ' ').trim();
            for (const optionSelector of optionSelectors || []) {
                for (const option of document.querySelectorAll(optionSelector)) {
                    if (!isVisible(option) || !['aria-selected', 'aria-checked'].some(attr => option.getAttribute(attr) === 'true')) continue;
                    const label = modelControlText(option);
                    if (label) return label;
                }
            }
            const label = modelControlText(picker);
            if (label) return label;
        }
    }
    return null;
}

function modeControlLabel(el) {
    const values = [el.innerText, el.getAttribute?.('aria-label'), el.getAttribute?.('title'), el.getAttribute?.('data-mode')];
    const normalizedValues = values
        .filter(Boolean)
        .map(v => String(v).normalize('NFKC').replace(/[\u200B-\u200D\uFEFF]/g, '').trim())
        .filter(Boolean);
    for (const raw of normalizedValues) {
        const full = raw.replace(/\s+/g, ' ').toLowerCase();
        if (/\b(?:new chat|temporary chat)\b/.test(full)) return null;
    }
    const modeRe = /^(?:(?:switch to|select|use) )?(chat|task)(?: mode)?$/i;
    const badgeRe = /^(?:\(?beta\)?|\(?new\)?|\(?preview\)?|\(?experimental\)?|labs)$/i;
    const singleLineRe = /^(?:[a-z]+_[a-z0-9_]+ )?(?:(?:switch to|select|use) )?(chat|task)(?: mode)?(?: (?:\(?beta\)?|\(?new\)?|\(?preview\)?|\(?experimental\)?|labs))?$/i;
    for (const raw of normalizedValues) {
        const full = raw.replace(/\s+/g, ' ');
        const fullMatch = singleLineRe.exec(full);
        if (fullMatch) return fullMatch[1].toLowerCase();
        const lines = raw.split(/\r?\n/).map(line => line.trim()).filter(Boolean);
        if (lines.length > 1 && lines.length <= 4) {
            let foundMode = null;
            let valid = true;
            for (const line of lines) {
                const m = modeRe.exec(line);
                if (m) {
                    if (foundMode && foundMode !== m[1].toLowerCase()) { valid = false; break; }
                    foundMode = m[1].toLowerCase();
                    continue;
                }
                if (badgeRe.test(line)) continue;
                // Material icon ligatures are strictly lowercase single tokens (e.g. spark, auto_awesome).
                if (/^[a-z][a-z0-9_]*$/.test(line)) continue;
                valid = false;
                break;
            }
            if (valid && foundMode) return foundMode;
        }
    }
    const testId = el.getAttribute?.('data-test-id') || '';
    if (/mode/i.test(testId)) {
        const tokens = testId.toLowerCase().match(/[a-z0-9]+/g) || [];
        if (tokens.includes('task')) return 'task';
        if (tokens.includes('chat')) return 'chat';
    }
    return null;
}

function isModeControlActive(el) {
    const active = node => {
        if (!node) return false;
        const current = node.getAttribute?.('aria-current');
        if (node.getAttribute?.('aria-pressed') === 'true'
            || node.getAttribute?.('aria-selected') === 'true'
            || node.getAttribute?.('aria-checked') === 'true'
            || node.checked === true
            || (current && current !== 'false')) return true;
        return String(node.className?.baseVal ?? node.className ?? '')
            .split(/\s+/).some(token => /(?:^|[-_])(selected|active|checked)$/i.test(token));
    };
    return active(el) || active(el.parentElement) || active(el.closest?.('gem-segmented-button, mat-button-toggle'));
}

function findModeControls(selectors, input) {
    const candidates = new Map();
    for (const selector of selectors || []) {
        try { for (const el of document.querySelectorAll(selector)) candidates.set(el, true); } catch (_) { /* ignore invalid overrides */ }
    }
    const semanticSelectors = ['button', '[role="button"]', '[role="tab"]', '[role="radio"]', '[role="menuitemradio"]', '[role="menuitem"]', '[role="option"]'];
    for (const selector of semanticSelectors) {
        for (const el of document.querySelectorAll(selector)) if (!candidates.has(el)) candidates.set(el, false);
    }
    const inputAncestors = new Set();
    for (let node = input, depth = 0; node && depth < 20; node = node.parentElement, depth++) {
        const ancestorTag = node.tagName?.toLowerCase();
        if (ancestorTag === 'body' || ancestorTag === 'html' || ancestorTag === 'main' || node.getAttribute?.('role') === 'main') break;
        inputAncestors.add(node);
    }
    const inputMain = input?.closest?.('main,[role="main"]') || null;
    const controls = [...candidates].flatMap(([el, customSelector]) => {
        const tag = el.tagName?.toLowerCase();
        const role = el.getAttribute?.('role');
        const actionable = customSelector || tag === 'button' || ['button', 'tab', 'radio', 'menuitemradio', 'menuitem', 'option'].includes(role);
        if (!actionable || !isVis(el) || el.closest?.('bard-sidenav,side-navigation-content,nav,[role="navigation"],user-query,message-content,model-response,conversation-list,[data-test-id="all-conversations"]')) return [];
        if (el.disabled || el.hasAttribute?.('disabled') || el.getAttribute?.('aria-disabled') === 'true') return [];
        const style = getComputedStyle(el);
        if (style.pointerEvents === 'none' || style.opacity === '0') return [];
        const mode = modeControlLabel(el);
        if (!mode) return [];
        let sameInputRegion = false;
        for (let node = el, depth = 0; node && depth < 20; node = node.parentElement, depth++) {
            if (inputAncestors.has(node)) { sameInputRegion = true; break; }
        }
        const sameMain = !!inputMain && el.closest?.('main,[role="main"]') === inputMain;
        return [{ el, mode, active: isModeControlActive(el), sameInputRegion, sameMain, fallbackPair: false }];
    });
    const hasScoped = controls.some(c => c.sameInputRegion || c.sameMain);
    if (!hasScoped) {
        const hasChat = controls.some(c => c.mode === 'chat');
        const hasTask = controls.some(c => c.mode === 'task');
        if (hasChat && hasTask) {
            for (const c of controls) c.fallbackPair = true;
        }
    }
    return controls.sort((a, b) => Number(b.sameInputRegion) - Number(a.sameInputRegion)
        || Number(b.sameMain) - Number(a.sameMain)
        || Number(b.fallbackPair) - Number(a.fallbackPair));
}

// === MENTION_HELPERS_START ===
function normalizeMentionText(text) {
    return String(text || '')
        .normalize('NFKC')
        .replace(/[\u200B-\u200D\uFEFF]/g, '')
        .trim();
}

function sanitizeMentionCandidate(text) {
    const cleaned = normalizeMentionText(text).replace(/\s+/g, ' ').trim();
    return cleaned.length > 60 ? cleaned.slice(0, 60) : cleaned;
}

function isMentionElementDisabled(el) {
    if (!el) return true;
    if (el.disabled === true || el.hasAttribute?.('disabled')) return true;
    if (el.getAttribute?.('aria-disabled') === 'true') return true;
    const cls = String(el.className?.baseVal ?? el.className ?? '').split(/\s+/);
    if (cls.includes('mat-mdc-menu-item-disabled') || cls.includes('disabled')) return true;
    if (el.closest?.('[hidden],[aria-hidden="true"],[inert]')) return true;
    return false;
}

function findMentionOption(selectors, target, domClick) {
    const needle = normalizeMentionText(target).replace(/^@/, '').toLowerCase();
    const collected = [];
    const seen = new Set();
    for (const q of selectors || []) {
        let nodes = [];
        try { nodes = Array.from(document.querySelectorAll(q)); } catch (_) { nodes = []; }
        for (const el of nodes) {
            if (seen.has(el)) continue;
            seen.add(el);
            if (!isVis(el) || isMentionElementDisabled(el)) continue;
            const st = getComputedStyle(el);
            if (st.opacity === '0' || st.pointerEvents === 'none') continue;
            collected.push(el);
        }
    }
    // Prefer leaf actionable items: skip outer wrappers containing another candidate option.
    const leafItems = collected.filter(el => !collected.some(other => other !== el && el.contains?.(other)));

    const extractLines = (el) => {
        const titleEl = el.querySelector?.('.at-mentions-v2-item-title');
        const sources = [
            titleEl ? titleEl.innerText : null,
            el.getAttribute?.('aria-label'),
            el.innerText,
        ];
        const lines = [];
        for (const src of sources) {
            if (!src) continue;
            for (const rawLine of String(src).split(/\r?\n/)) {
                const line = normalizeMentionText(rawLine).replace(/^@/, '').trim();
                if (line) lines.push(line);
            }
        }
        return lines;
    };

    const candidates = [];
    const seenLabels = new Set();
    const entries = leafItems.map(el => {
        const lines = extractLines(el);
        const display = sanitizeMentionCandidate(lines[0] || '');
        if (display && !seenLabels.has(display) && candidates.length < 5) {
            seenLabels.add(display);
            candidates.push(display);
        }
        return { el, lines, display };
    });

    const prefixBadgeRe = /^(?:\s*[·•\-–—:|/]\s*.+|\s*\([^)]+\)|\s+(?:connector|skill|mcp|app|beta|new|preview|tool|tools|extension))$/i;
    let matched = null;
    if (needle) {
        matched = entries.find(({ lines }) => lines.some(line => line.toLowerCase() === needle))
            || entries.find(({ lines }) => lines.some(line => {
                const lower = line.toLowerCase();
                return lower.startsWith(needle) && prefixBadgeRe.test(lower.slice(needle.length));
            }));
    }

    if (matched) {
        if (typeof matched.el.scrollIntoView === 'function') {
            matched.el.scrollIntoView({ block: 'center', inline: 'center' });
        }
        const r = matched.el.getBoundingClientRect();
        if (domClick === true) matched.el.click();
        return {
            found: true,
            x: r.left + r.width / 2,
            y: r.top + r.height / 2,
            w: r.width,
            h: r.height,
            label: matched.display,
            candidates,
        };
    }

    let menuVisible = leafItems.length > 0;
    if (!menuVisible) {
        try {
            menuVisible = Array.from(document.querySelectorAll('.at-mentions-v2-panel, .at-mentions-menu-redesign-panel')).some(isVis);
        } catch (_) { /* ignore */ }
    }
    return { found: false, menuVisible, candidates };
}

function isMentionChipSelected(inputSelectors, chipSelectors, target) {
    const needle = normalizeMentionText(target).replace(/^@/, '').toLowerCase();
    if (!needle) return false;

    const noiseLineRe = /^(?:close|remove|×|✕|✖|x)$/i;
    const trailingNoiseRe = /\s*(?:×|✕|✖|close|remove)$/i;
    const matchesTarget = (raw) => {
        const cleaned = normalizeMentionText(raw).replace(/^@/, '').trim().toLowerCase();
        if (!cleaned) return false;
        if (cleaned === needle) return true;
        if (cleaned === `remove ${needle}`
            || cleaned === `${needle} connector`
            || cleaned === `${needle} skill`
            || cleaned === `${needle} app`
            || cleaned === `remove ${needle} connector`
            || cleaned === `remove ${needle} skill`
            || cleaned === `remove ${needle} app`) {
            return true;
        }
        return false;
    };

    const chipMatches = (chip) => {
        const attrVals = [
            chip.getAttribute?.('data-doc-chip-title'),
            chip.getAttribute?.('data-chip-raw-text'),
            chip.getAttribute?.('data-mention'),
            chip.getAttribute?.('aria-label'),
            chip.querySelector?.('.inline-chip-label')?.innerText,
        ];
        if (attrVals.some(matchesTarget)) return true;
        const text = normalizeMentionText(chip.innerText);
        if (!text) return false;
        for (const rawLine of text.split(/\r?\n/)) {
            const line = normalizeMentionText(rawLine);
            if (!line || noiseLineRe.test(line)) continue;
            if (matchesTarget(line)) return true;
            const stripped = line.replace(trailingNoiseRe, '').trim();
            if (stripped && matchesTarget(stripped)) return true;
        }
        return false;
    };

    for (const selector of inputSelectors || []) {
        let inputs = [];
        try { inputs = Array.from(document.querySelectorAll(selector)); } catch (_) { inputs = []; }
        for (const input of inputs) {
            if (!isVis(input)) continue;
            const scope = input.closest?.('input-area-v2, .input-area-container, form')
                || input.closest?.('rich-textarea, [role="group"]')
                || input.parentElement
                || input;
            const chipNodes = new Set();
            for (const q of chipSelectors || []) {
                for (const root of scope === input ? [input] : [input, scope]) {
                    try {
                        for (const node of root.querySelectorAll(q)) chipNodes.add(node);
                    } catch (_) { /* ignore invalid selector */ }
                }
            }
            for (const el of chipNodes) {
                if (!el || el === input) continue;
                if (el.getAttribute?.('contenteditable') === 'true') continue;
                if (el.contains?.(input)) continue;
                if (!isVis(el) || el.closest?.('[hidden],[aria-hidden="true"],[inert]')) continue;
                // Lexical uses ordinary bold text for selected mentions. Do not apply
                // the looser toolbar-chip matching rules to formatted editor text.
                if (el.matches('strong[data-lexical-text="true"]')) {
                    if (el.closest('[data-lexical-editor="true"]') === input
                        && normalizeMentionText(el.innerText).toLowerCase() === '@' + needle) return true;
                    continue;
                }
                if (chipMatches(el)) return true;
            }
        }
    }
    return false;
}
