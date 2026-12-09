const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const source = fs.readFileSync(path.join(__dirname, '../src-tauri/src/incoming-calls.js'), 'utf8');
const context = {module: {exports: {}}};
vm.runInNewContext(source, context);
const api = context.module.exports;

function stream() {
  const listeners = [];
  return {listeners, observeChanges() { return {subscribe(listener) { listeners.push(listener); return {unsubscribe() {}}; }}; },
    emit(event) { listeners.forEach(listener => listener(event)); }};
}
function fixture(service = stream()) {
  const sent = [], timers = new Map(); let next = 1, scans = 0;
  const adapter = api.createAdapter({
    findService() { scans++; return service; },
    notify(state, caller) { sent.push([state, caller]); },
    setTimer(callback) { timers.set(next, callback); return next++; },
    clearTimer(id) { timers.delete(id); }
  });
  return {service, sent, timers, adapter, scans: () => scans};
}
function toast(scenario, options = {}) {
  return {type: 'CommandStart', context: {target: 'internal-command-handler',
    entityCommand: {entityOptions: {isIncomingCall: true, crossClientScenarioName: scenario, ...options}}}};
}

test('ringing toast reports the caller; its dismissal ends the ringing once', () => {
  const f = fixture(); f.adapter.start();
  assert.equal(f.service.listeners.length, 1);
  f.service.emit(toast('incoming_call', {title: 'Jane Doe', text: 'is calling'}));
  f.service.emit(toast(null));
  f.service.emit(toast(null));
  assert.deepEqual(f.sent, [['ringing', 'Jane Doe'], ['ended', null]]);
});

test('phone and call-queue scenarios ring; a phone caller prefers the matched name', () => {
  const f = fixture(); f.adapter.start();
  f.service.emit(toast('incoming_pstn_call', {title: '+33 1 23 45 67 89', text: 'Jane Doe'}));
  f.service.emit(toast('incoming_pstn_call', {title: '+33 1 23 45 67 89', text: '+33 1 23 45 67 89'}));
  f.service.emit(toast('conference_incoming_call_queue_call', {title: 'Support'}));
  assert.deepEqual(f.sent.map(([, caller]) => caller), ['Jane Doe', '+33 1 23 45 67 89', 'Support']);
});

test('answering (call screen rendered) stops the ringing', () => {
  const f = fixture(); f.adapter.start();
  f.service.emit(toast('incoming_call', {title: 'Jane Doe'}));
  f.service.emit({type: 'ScenarioMarked', context: {target: 'use-command-reporting-callbacks', step: 'calling-screen-rendered'}});
  assert.deepEqual(f.sent.at(-1), ['ended', null]);
});

test('unrelated commands, targets and toasts are ignored', () => {
  const f = fixture(); f.adapter.start();
  f.service.emit({type: 'CommandEnd', context: {target: 'internal-command-handler', entityCommand: {entityOptions: {isIncomingCall: true, crossClientScenarioName: 'incoming_call'}}}});
  f.service.emit({type: 'CommandStart', context: {target: 'other', entityCommand: {entityOptions: {isIncomingCall: true, crossClientScenarioName: 'incoming_call'}}}});
  f.service.emit({type: 'CommandStart', context: {target: 'internal-command-handler', entityCommand: {entityOptions: {crossClientScenarioName: 'incoming_call', title: 'chat'}}}});
  f.service.emit({type: 'CommandStart', context: {target: 'internal-command-handler', step: 'calling-screen-rendered'}});
  f.service.emit(null);
  assert.deepEqual(f.sent, []);
});

test('caller names are bounded and malformed events never throw', () => {
  const f = fixture(); f.adapter.start();
  f.service.emit(toast('incoming_call', {title: 'x'.repeat(1000)}));
  assert.equal(f.sent[0][1].length, 256);
  let invoked = false;
  f.service.emit({type: 'CommandStart', get context() { invoked = true; throw Error('hostile'); }});
  assert.equal(invoked, false, 'accessors are read through descriptors, never invoked');
  assert.equal(f.sent.length, 1);
});

test('discovery retries until the service exists, subscribes once, then stops', () => {
  let service = null;
  const sent = [], timers = new Map();
  const adapter = api.createAdapter({findService() { return service; }, notify(...args) { sent.push(args); },
    setTimer(callback) { timers.set(1, callback); return 1; }, clearTimer(id) { timers.delete(id); }});
  adapter.start();
  assert.equal(timers.size, 1);
  service = stream(); timers.get(1)();
  assert.equal(timers.size, 0);
  assert.equal(service.listeners.length, 1);
  adapter.start();
  assert.equal(service.listeners.length, 1);
});

test('discovery walks React provider props to commandChangeReportingService only', () => {
  const service = stream();
  const fiber = {memoizedProps: {coreServices: {commandChangeReportingService: service}}};
  const container = {'__reactContainer$x': {child: fiber}};
  const document = {getElementById: id => id === 'app' ? container : null};
  assert.equal(api.discover(document), service);
  assert.equal(api.discover({getElementById: () => null}), null);
  assert.doesNotMatch(source, /console\.|localStorage|indexedDB|innerText|textContent/);
});
