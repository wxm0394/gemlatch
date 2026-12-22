const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'src', 'gemini_probe.js'), 'utf8');
const fixture = require('./fixtures/gemini-mode-controls.json');

class Element {
    constructor(tag, attrs = {}, text = '', children = []) {
        this.tagName = tag.toUpperCase();
        this.attrs = attrs;
        this.innerText = text;
        this.children = children;
        this.disabled = Object.hasOwn(attrs, 'disabled');
        this.className = attrs.class || '';
        for (const child of children) child.parentElement = this;
    }
    getAttribute(name) { return this.attrs[name] ?? null; }
    hasAttribute(name) { return Object.hasOwn(this.attrs, name); }
    matches(selector) {
        return selector.split(',').some(part => {
            const descendant = part.trim().split(/\s+/).at(-1);
            const match = /^([\w-]+)?(?:\.([\w-]+))?(?:\[([\w-]+)(?:="([^"]*)")?\])?$/.exec(descendant);
            assert.ok(match, `unsupported fixture selector ${selector}`);
            const [, tag, cls, attr, value] = match;
            return (!tag || this.tagName.toLowerCase() === tag.toLowerCase())
                && (!cls || this.className.split(/\s+/).includes(cls))
                && (!attr || (value === undefined ? this.hasAttribute(attr) : this.getAttribute(attr) === value));
        });
    }
    closest(selector) {
        for (let node = this; node; node = node.parentElement) if (node.matches(selector)) return node;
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
    getBoundingClientRect() { return { width: 20, height: 20 }; }
}

const main = new Element('main', {}, '', []);
const input = new Element(fixture.input.tag, { role: fixture.input.role }, '');
// Build the real depth-11 ancestor chain from input up to input-container.
const sharedContainer = new Element('input-container', {}, '', []);
let inputBranch = input;
for (const ancestorTag of fixture.input.ancestors.slice(0, -1)) {
    inputBranch = new Element(ancestorTag, {}, '', [inputBranch]);
}
sharedContainer.children.push(inputBranch);
inputBranch.parentElement = sharedContainer;

const controlGroup = new Element('div', {}, '', []);
const controls = fixture.controls.map(control => new Element(control.tag, {
    'aria-pressed': control.ariaPressed,
    class: control.class,
}, control.text));
for (let index = 0; index < controls.length; index++) {
    const fixtureControl = fixture.controls[index];
    controlGroup.children.push(new Element(fixtureControl.parentTag, { class: fixtureControl.parentClass }, '', [controls[index]]));
}
for (const child of controlGroup.children) child.parentElement = controlGroup;

let controlBranch = controlGroup;
for (const ancestorTag of fixture.ancestorsFromControl.slice(1, -1)) {
    controlBranch = new Element(ancestorTag, {}, '', [controlBranch]);
}
sharedContainer.children.push(controlBranch);
controlBranch.parentElement = sharedContainer;

main.children.push(sharedContainer);
sharedContainer.parentElement = main;
const sidebar = new Element('nav', {}, '', [new Element('button', {}, 'Task')]);
const body = new Element('body', {}, '', [sidebar, main]);
const makeDocument = (root) => ({
    querySelectorAll(selector) {
        if (selector.includes(' ')) {
            const [parentSelector, childSelector] = selector.split(/\s+/, 2);
            return root.querySelectorAll(parentSelector).flatMap(parent => parent.querySelectorAll(childSelector));
        }
        return root.querySelectorAll(selector);
    },
});
const context = {
    document: makeDocument(body),
    isVis: () => true,
    getComputedStyle: () => ({ display: 'block', visibility: 'visible', pointerEvents: 'auto', opacity: '1' }),
};
const helpers = vm.runInNewContext(`${source}\n({ findModeControls, modeControlLabel, isModeControlActive })`, context);
const modes = helpers.findModeControls(['gem-segmented-button button', 'button[aria-pressed]'], input);
assert.equal(JSON.stringify(modes.map(item => [item.mode, item.active])), JSON.stringify([['chat', true], ['task', false]]));
assert.equal(modes.every(item => item.sameInputRegion), true, 'depth-11 input-container should set sameInputRegion=true');
assert.equal(modes.every(item => item.sameMain), true);

// Icon/badge labels and strict rejections.
for (const sample of fixture.iconBadgeLabels) {
    assert.equal(
        helpers.modeControlLabel(new Element('button', {}, sample.text)),
        sample.expected,
        `modeControlLabel(${JSON.stringify(sample.text)})`,
    );
}
assert.equal(
    helpers.modeControlLabel(new Element('button', { 'aria-label': 'Turn on temporary chat' }, 'Chat')),
    null,
    'aria-label Turn on temporary chat must be rejected even if innerText is Chat',
);

// gem-segmented-button-selected without aria-pressed.
delete controls[0].attrs['aria-pressed'];
delete controls[1].attrs['aria-pressed'];
const classOnlyModes = helpers.findModeControls(['gem-segmented-button button'], input);
assert.equal(
    JSON.stringify(classOnlyModes.map(item => [item.mode, item.active])),
    JSON.stringify([['chat', true], ['task', false]]),
    'gem-segmented-button-selected class should mark control active without aria-pressed',
);

// Toggle active via aria-pressed on Task.
controls[0].parentElement.className = 'gem-segmented-button gem-segmented-button-size-small';
controls[0].attrs['aria-pressed'] = 'false';
controls[1].attrs['aria-pressed'] = 'true';
assert.equal(JSON.stringify(helpers.findModeControls(['gem-segmented-button button'], input)
    .filter(item => item.active).map(item => item.mode)), JSON.stringify(['task']));

// aria-selected button discovery.
const ariaTask = new Element('button', { 'aria-label': 'Switch to Task mode', 'aria-selected': 'true' });
controlGroup.children.push(ariaTask);
ariaTask.parentElement = controlGroup;
assert.equal(helpers.findModeControls([], input).some(item => item.mode === 'task' && item.active), true);

// role="radio" with aria-checked="true" and mat-button-toggle-checked.
const radioContainer = new Element('div', { role: 'radiogroup' }, '', fixture.radioControls.map(rc =>
    new Element(rc.tag, { role: rc.role, 'aria-checked': rc.ariaChecked }, rc.text),
));
controlGroup.children.push(radioContainer);
radioContainer.parentElement = controlGroup;
const radioModes = helpers.findModeControls([], input).filter(item => item.el.getAttribute('role') === 'radio');
assert.equal(JSON.stringify(radioModes.map(item => [item.mode, item.active])), JSON.stringify([['chat', false], ['task', true]]));

const toggleWrapper = new Element('mat-button-toggle', { class: 'mat-button-toggle mat-button-toggle-checked' }, '', [
    new Element('button', {}, 'Task'),
]);
assert.equal(helpers.isModeControlActive(toggleWrapper.children[0]), true);

// Header Chat/Task pair outside <main> when <main> has no mode controls.
const headerMain = new Element('main', {}, '', [new Element('div', { role: 'textbox' }, '')]);
const headerInput = headerMain.children[0];
const headerBar = new Element('header', {}, '', fixture.headerPair.map(h =>
    new Element(h.tag, { 'aria-pressed': h.ariaPressed, class: h.class }, h.text),
));
const headerBody = new Element('body', {}, '', [
    new Element('nav', {}, '', [new Element('button', { 'aria-pressed': 'true' }, 'Chat')]),
    headerBar,
    headerMain,
]);
context.document = makeDocument(headerBody);
const headerModes = helpers.findModeControls([], headerInput);
assert.equal(
    JSON.stringify(headerModes.map(item => [item.mode, item.active, item.sameInputRegion, item.sameMain, item.fallbackPair])),
    JSON.stringify([['chat', false, false, false, true], ['task', true, false, false, true]]),
    'visible header Chat/Task pair outside main should be accepted as fallbackPair when main has no mode controls',
);
console.log('Gemini mode discovery fixtures passed');
const { currentWebModel } = vm.runInNewContext(source + '\n({ currentWebModel })');
const modelPicker = new Element('button', { 'aria-label': 'Open mode picker, currently Neon High' }, 'NeonHigh', [
    new Element('span', {}, 'Neon'), new Element('span', {}, 'High'),
]);
const selectedModel = new Element('div', { 'aria-checked': 'true' }, 'Deeper analysis 4 Neon');
const modelDocument = { querySelectorAll: selector => selector === 'picker' ? [modelPicker] : [selectedModel] };
assert.equal(currentWebModel(modelDocument, ['picker'], ['option'], () => true), 'Neon High');
delete modelPicker.attrs['aria-label'];
assert.equal(currentWebModel(modelDocument, ['picker'], ['option'], () => true), 'Deeper analysis 4 Neon');
selectedModel.attrs['aria-checked'] = 'false';
assert.equal(currentWebModel(modelDocument, ['picker'], ['option'], () => true), 'Neon High');
assert.equal(currentWebModel({ querySelectorAll: () => [] }, ['picker'], ['option'], () => true), null);
assert.equal(currentWebModel(modelDocument, ['picker'], ['option'], () => false), null);
console.log('Gemini model label and missing-picker fixtures passed');
