const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'src', 'gemini_probe.js'), 'utf8');
const fixture = require('./fixtures/gemini-mention-v2.json');

class Element {
    constructor(tag, attrs = {}, text = '', children = [], rect = null) {
        this.tagName = tag.toUpperCase();
        this.attrs = { ...attrs };
        this._text = text;
        this.children = children;
        this.disabled = Object.hasOwn(attrs, 'disabled') && attrs.disabled !== false;
        this.className = attrs.class || '';
        this.rect = rect || { left: 10, top: 20, width: 120, height: 32 };
        this.clicked = false;
        this.scrolled = false;
        for (const child of children) child.parentElement = this;
    }

    get innerText() {
        if (this._text !== null && this._text !== undefined && this._text !== '') return this._text;
        return this.children.map(c => c.innerText).filter(Boolean).join('\n');
    }

    getAttribute(name) {
        return Object.hasOwn(this.attrs, name) ? this.attrs[name] : null;
    }

    hasAttribute(name) {
        return Object.hasOwn(this.attrs, name) && this.attrs[name] !== false;
    }

    click() {
        this.clicked = true;
    }

    scrollIntoView() {
        this.scrolled = true;
    }

    getBoundingClientRect() {
        return this.rect;
    }

    contains(other) {
        for (let node = other; node; node = node.parentElement) {
            if (node === this) return true;
        }
        return false;
    }

    _matchesSingle(simple) {
        let rest = simple.trim();
        if (!rest) return false;
        let tag = null;
        const tagMatch = /^([\w-]+)/.exec(rest);
        if (tagMatch) {
            tag = tagMatch[1].toLowerCase();
            rest = rest.slice(tagMatch[0].length);
        }
        if (tag && this.tagName.toLowerCase() !== tag) return false;

        const classes = [];
        const attrs = [];
        while (rest.length > 0) {
            const clsMatch = /^\.([\w-]+)/.exec(rest);
            if (clsMatch) {
                classes.push(clsMatch[1]);
                rest = rest.slice(clsMatch[0].length);
                continue;
            }
            const attrMatch = /^\[([\w-]+)(?:(\*?=)"([^"]*)")?\]/.exec(rest);
            if (attrMatch) {
                attrs.push([attrMatch[1], attrMatch[2], attrMatch[3]]);
                rest = rest.slice(attrMatch[0].length);
                continue;
            }
            assert.fail(`unsupported fixture selector fragment: ${simple} (at ${rest})`);
        }
        const ownClasses = this.className.split(/\s+/).filter(Boolean);
        for (const cls of classes) {
            if (!ownClasses.includes(cls)) return false;
        }
        for (const [name, op, value] of attrs) {
            const actual = this.getAttribute(name);
            if (actual === null) return false;
            if (op === '=' && actual !== value) return false;
            if (op === '*=' && !actual.includes(value)) return false;
        }
        return true;
    }

    matches(selector) {
        return selector.split(',').some(part => {
            const tokens = part.trim().split(/\s+/);
            if (!this._matchesSingle(tokens.at(-1))) return false;
            let cursor = this.parentElement;
            for (let i = tokens.length - 2; i >= 0; i--) {
                while (cursor && !cursor._matchesSingle(tokens[i])) cursor = cursor.parentElement;
                if (!cursor) return false;
                cursor = cursor.parentElement;
            }
            return true;
        });
    }

    closest(selector) {
        for (let node = this; node; node = node.parentElement) {
            if (node.matches(selector)) return node;
        }
        return null;
    }

    querySelectorAll(selector) {
        const results = [];
        for (const child of this.children) {
            if (child.matches(selector)) results.push(child);
            results.push(...child.querySelectorAll(selector));
        }
        return results;
    }

    querySelector(selector) {
        return this.querySelectorAll(selector)[0] || null;
    }
}

function makeHarness(body) {
    const context = {
        document: {
            querySelectorAll: (selector) => body.querySelectorAll(selector),
            querySelector: (selector) => body.querySelector(selector),
        },
        isVis: (el) => !!el && el.getAttribute('class') !== 'invisible' && !el.hasAttribute('hidden'),
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', pointerEvents: 'auto', opacity: '1' }),
    };
    return vm.runInNewContext(`${source}\n({ findMentionOption, isMentionChipSelected })`, context);
}

// 1. Live at-mentions-v2 menu matching (exact title, badge/subtitle, disabled skipped, wrapper skipped).
const groupNodes = fixture.menuGroups.map(group => {
    const titleEl = new Element('div', { class: 'at-mentions-v2-group-title' }, group.title);
    const itemNodes = group.items.map(item => {
        const titleSpan = new Element('span', { class: 'at-mentions-v2-item-title' }, item.title);
        const subSpan = item.subtitle ? [new Element('span', { class: 'at-mentions-v2-item-subtitle' }, item.subtitle)] : [];
        const attrs = {
            role: 'menuitem',
            class: item.disabled ? 'at-mentions-v2-item mat-mdc-menu-item-disabled' : 'at-mentions-v2-item',
            'aria-label': item.ariaLabel,
        };
        if (item.disabled) {
            attrs.disabled = true;
            attrs['aria-disabled'] = 'true';
        }
        const btn = new Element('button', attrs, '', [titleSpan, ...subSpan], item.rect);
        // Wrap MY in an outer container that also matches [role="menuitem"] to verify wrapper skipping.
        if (item.title === 'MY') {
            return new Element('div', { role: 'menuitem', class: 'mention-item outer-wrapper' }, '', [btn], {
                left: 0,
                top: 0,
                width: 400,
                height: 60,
            });
        }
        return btn;
    });
    return new Element('div', { role: 'group', class: 'at-mentions-v2-group' }, '', [titleEl, ...itemNodes]);
});

const overlayBody = new Element('body', {}, '', [
    new Element('div', { class: 'cdk-overlay-container' }, '', [
        new Element('div', { class: 'cdk-overlay-pane at-mentions-menu-redesign-panel' }, '', [
            new Element('infinite-scroller', { role: 'menu', class: 'at-mentions-v2-panel' }, '', groupNodes),
        ]),
    ]),
]);
const menuHelpers = makeHarness(overlayBody);

// Exact match prefers leaf button (not outer wrapper) and does not DOM-click when domClick=false.
const exactRes = menuHelpers.findMentionOption(fixture.mentionOptionSelectors, 'MY', false);
assert.equal(exactRes.found, true);
assert.equal(exactRes.label, 'MY');
assert.equal(exactRes.x, 210);
assert.equal(exactRes.y, 220);
assert.equal(exactRes.candidates.length, 5, 'candidates capped at 5');
const outerWrapper = overlayBody.querySelector('.outer-wrapper');
const leafMyBtn = overlayBody.querySelector('button.at-mentions-v2-item');
assert.equal(outerWrapper.clicked, false);
assert.equal(leafMyBtn.clicked, false);

// domClick=true clicks the leaf button, NOT the outer wrapper.
const domClickRes = menuHelpers.findMentionOption(fixture.mentionOptionSelectors, '@my', true);
assert.equal(domClickRes.found, true);
assert.equal(leafMyBtn.clicked, true);
assert.equal(outerWrapper.clicked, false);

// Prefix/badge matches: "Gemlatch · Connector" and "Codex (MCP)".
const badgeRes = menuHelpers.findMentionOption(fixture.mentionOptionSelectors, 'gemlatch', false);
assert.equal(badgeRes.found, true);
assert.equal(badgeRes.label, 'Gemlatch · Connector');

const parenRes = menuHelpers.findMentionOption(fixture.mentionOptionSelectors, 'codex', false);
assert.equal(parenRes.found, true);
assert.equal(parenRes.label, 'Codex (MCP)');

// Disabled item is skipped.
const disabledRes = menuHelpers.findMentionOption(fixture.mentionOptionSelectors, 'DisabledApp', false);
assert.equal(disabledRes.found, false);
assert.equal(disabledRes.menuVisible, true);
assert.equal(disabledRes.candidates.includes('DisabledApp'), false);

// Unrelated substring "MYExtra" must NOT match "MY" when MY is absent.
const extraOnlyBody = new Element('body', {}, '', [
    new Element('div', { class: 'cdk-overlay-container' }, '', [
        new Element('button', { role: 'menuitem', class: 'at-mentions-v2-item', 'aria-label': 'MYExtra' }, '', [
            new Element('span', { class: 'at-mentions-v2-item-title' }, 'MYExtra'),
        ]),
    ]),
]);
const extraHelpers = makeHarness(extraOnlyBody);
const noSubstr = extraHelpers.findMentionOption(fixture.mentionOptionSelectors, 'MY', false);
assert.equal(noSubstr.found, false);
assert.equal(noSubstr.menuVisible, true);
assert.equal(JSON.stringify(noSubstr.candidates), JSON.stringify(['MYExtra']));

// 2. Live inline-chip with \uFEFF and data-at-mention-chip="true" / data-doc-chip-title / .inline-chip-label.
const inlineChipBody = new Element('body', {}, '', [
    new Element('input-area-v2', {}, '', [
        new Element('rich-textarea', {}, '', [
            new Element('div', { class: 'ql-editor inline-chips-enabled', contenteditable: 'true' }, '', [
                new Element('p', {}, '', [
                    new Element('span', { class: 'inline-chip', 'data-chip-raw-text': '@MY' }, '', [
                        new Element('span', {}, '\uFEFF'),
                        new Element('span', { contenteditable: 'false' }, '', [
                            new Element('span', {
                                class: 'inline-chip-pill',
                                dir: 'auto',
                                'data-at-mention-chip': 'true',
                                'data-mention-tool-name': 'custom_mcp__123',
                                'data-doc-chip-title': 'MY',
                            }, '', [
                                new Element('span', { class: 'inline-chip-leading inline-chip-leading--empty', 'aria-hidden': 'true' }, ''),
                                new Element('span', { class: 'inline-chip-label' }, 'MY'),
                            ]),
                        ]),
                        new Element('span', {}, '\uFEFF'),
                    ]),
                ]),
            ]),
        ]),
    ]),
]);
const inlineChipHelpers = makeHarness(inlineChipBody);
assert.equal(inlineChipHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, 'MY'), true);
assert.equal(inlineChipHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, '@my'), true);
assert.equal(inlineChipHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, 'OtherApp'), false);

// 3. External toolbar chip in input-area-v2 (outside rich-textarea) with close button × / close.
const externalChipBody = new Element('body', {}, '', [
    new Element('input-area-v2', {}, '', [
        new Element('div', { class: 'input-area-container' }, '', [
            new Element('div', { class: 'selected-chips-bar' }, '', [
                new Element('div', { class: 'mention-chip', 'aria-label': 'Remove Gemlatch' }, 'Gemlatch\n×'),
                new Element('div', { class: 'tool-chip' }, 'Workspace close'),
            ]),
            new Element('rich-textarea', {}, '', [
                new Element('div', { class: 'ql-editor inline-chips-enabled', contenteditable: 'true' }, 'hello'),
            ]),
        ]),
    ]),
]);
const externalChipHelpers = makeHarness(externalChipBody);
assert.equal(externalChipHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, 'Gemlatch'), true);
assert.equal(externalChipHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, 'Workspace'), true);
assert.equal(externalChipHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, 'Missing'), false);

// 4. CRITICAL NEGATIVE REGRESSION: plain typed @MY inside div.ql-editor.inline-chips-enabled MUST return false!
const plainTypedBody = new Element('body', {}, '', [
    new Element('input-area-v2', {}, '', [
        new Element('rich-textarea', {}, '', [
            new Element('div', { class: 'ql-editor inline-chips-enabled', contenteditable: 'true' }, '', [
                new Element('p', {}, '@MY'),
            ]),
        ]),
    ]),
]);
const plainTypedHelpers = makeHarness(plainTypedBody);
assert.equal(
    plainTypedHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, 'MY'),
    false,
    'plain typed @MY inside ql-editor.inline-chips-enabled MUST NOT false-positive as a selected chip',
);

// 5. Live 2026-12-23 custom MCP item in Connectors (empty icon src, no Connect status, spaces in name).
const customMcpBody = new Element('body', {}, '', [
    new Element('div', { class: 'cdk-overlay-container' }, '', [
        new Element('div', { class: 'cdk-overlay-pane at-mentions-menu-redesign-panel' }, '', [
            new Element('infinite-scroller', { role: 'menu', class: 'at-mentions-v2-panel' }, '', [
                new Element('div', { role: 'group', class: 'at-mentions-v2-group' }, '', [
                    new Element('div', { class: 'at-mentions-v2-group-header' }, '', [
                        new Element('span', { class: 'at-mentions-v2-group-title' }, 'Connectors'),
                    ]),
                    new Element('div', { role: 'none', class: 'at-mentions-v2-group-items' }, '', [
                        new Element('button', {
                            role: 'menuitem',
                            class: 'at-mentions-v2-item at-mentions-v2-item--active',
                            'data-item-key': '1:custom_mcp__example::Local Dev Mcp',
                            'aria-label': 'Local Dev Mcp',
                        }, '', [
                            new Element('img', { class: 'at-mentions-v2-item-icon', src: '' }),
                            new Element('div', { class: 'at-mentions-v2-item-content' }, '', [
                                new Element('span', { class: 'at-mentions-v2-item-title' }, 'Local Dev Mcp'),
                            ]),
                        ], { left: 790, top: 548, width: 628, height: 36 }),
                    ]),
                ]),
            ]),
        ]),
    ]),
]);
const customMcpHelpers = makeHarness(customMcpBody);
const customMatch = customMcpHelpers.findMentionOption(fixture.mentionOptionSelectors, 'local dev mcp', false);
assert.equal(customMatch.found, true);
assert.equal(customMatch.label, 'Local Dev Mcp');

// 6. Live 2026-12-23 cold-start auto-chip without any Connectors overlay menu open.
const autoChipBody = new Element('body', {}, '', [
    new Element('input-area-v2', {}, '', [
        new Element('rich-textarea', {}, '', [
            new Element('div', { class: 'ql-editor inline-chips-enabled', contenteditable: 'true' }, '', [
                new Element('p', {}, '', [
                    new Element('span', { class: 'inline-chip', 'data-chip-raw-text': '@Local Dev Mcp' }, '', [
                        new Element('span', {}, '\uFEFF'),
                        new Element('span', { contenteditable: 'false' }, '', [
                            new Element('span', {
                                class: 'inline-chip-pill',
                                dir: 'auto',
                                'data-at-mention-chip': 'true',
                                'data-mention-tool-name': 'custom_mcp__example',
                                'data-doc-chip-title': 'Local Dev Mcp',
                            }, '', [
                                new Element('span', { class: 'inline-chip-leading inline-chip-leading--empty', 'aria-hidden': 'true' }, ''),
                                new Element('span', { class: 'inline-chip-label' }, 'Local Dev Mcp'),
                            ]),
                        ]),
                        new Element('span', {}, '\uFEFF'),
                    ]),
                ]),
            ]),
        ]),
    ]),
]);
const autoChipHelpers = makeHarness(autoChipBody);
const noMenu = autoChipHelpers.findMentionOption(fixture.mentionOptionSelectors, 'Local Dev Mcp', false);
assert.equal(noMenu.found, false);
assert.equal(noMenu.menuVisible, false);
assert.equal(
    autoChipHelpers.isMentionChipSelected(fixture.inputSelectors, fixture.mentionChipSelectors, 'Local Dev Mcp'),
    true,
);

// Lexical renders typed text as a span and a selected mention as a strong node (#68).
function lexicalSelected(tag, text, { outside = false, hidden = false, lexical = true } = {}) {
    const token = new Element(tag, { 'data-lexical-text': 'true', ...(hidden ? { hidden } : {}) }, text);
    const paragraph = new Element('p', {}, '', [
        ...(outside ? [] : [token]),
        new Element('span', { 'data-lexical-text': 'true' }, ' '),
    ]);
    const input = new Element('div', {
        role: 'textbox', contenteditable: 'true', 'data-lexical-editor': String(lexical),
    }, '', [paragraph]);
    const form = new Element('form', {}, '', [input, ...(outside ? [token] : [])]);
    return makeHarness(form).isMentionChipSelected(
        fixture.inputSelectors, fixture.mentionChipSelectors, 'Gemlatch',
    );
}

assert.equal(lexicalSelected('span', '@Gemlatch'), false);
assert.equal(lexicalSelected('strong', '@Gemlatch'), true);
assert.equal(lexicalSelected('strong', '@gemlatch'), true);
assert.equal(lexicalSelected('strong', 'Gemlatch'), false);
assert.equal(lexicalSelected('strong', '@Gemlatch Extra'), false);
assert.equal(lexicalSelected('strong', '@Gemlatch', { outside: true }), false);
assert.equal(lexicalSelected('strong', '@Gemlatch', { hidden: true }), false);
assert.equal(lexicalSelected('strong', '@Gemlatch', { lexical: false }), false);

console.log('Gemini mention v2 fixtures passed');
