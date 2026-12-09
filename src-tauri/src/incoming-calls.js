// Incoming-call alerts. Teams rings through an in-app toast, not the browser
// Notification API, so the notification bridge never sees calls. This observes
// Teams' command-reporting stream for its ringing toast and forwards only
// "ringing" (with the caller's display name) and "ended" to the native shell,
// which makes the call visible outside the window. Nothing is logged.
(function (root, factory) {
  var api = factory();
  if (typeof module === 'object' && module.exports) { module.exports = api; return; }
  if (root.top !== root || !root.isSecureContext || root.__msteamsIncomingCalls) return;
  var allowed = root.__msteamsAllowedNotificationOrigins;
  if (!Array.isArray(allowed) || !allowed.includes(root.location.origin)) return;
  var adapter = api.createAdapter({
    findService: function () { return api.discover(root.document); },
    notify: function (state, caller) {
      try {
        Promise.resolve(root.__TAURI_INTERNALS__.invoke('incoming_call', {state: state, caller: caller || null}))
          .catch(function () {});
      } catch (_) {}
    },
    setTimer: root.setInterval.bind(root), clearTimer: root.clearInterval.bind(root)
  });
  root.__msteamsIncomingCalls = {getStats: adapter.getStats};
  if (root.document.readyState === 'complete') adapter.start();
  else root.addEventListener('load', adapter.start, {once: true});
  root.addEventListener('focus', adapter.start);
})(typeof window === 'object' ? window : globalThis, function () {
  // Toast scenarios Teams uses while a call rings (1:1, phone and call queues).
  // Any other toast flagged isIncomingCall replaces/dismisses the ringing one.
  var RINGING = ['incoming_call', 'incoming_pstn_call', 'incoming_call_queue_call',
    'conference_incoming_call_queue_call'];
  // Command-stream step emitted once the call screen is shown (answered).
  var CONNECTED_STEP = 'calling-screen-rendered';
  var MAX_CALLER = 256;

  function object(value) { return value !== null && (typeof value === 'object' || typeof value === 'function'); }
  function own(value, key) {
    if (!object(value)) return undefined;
    try { var descriptor = Object.getOwnPropertyDescriptor(value, key); return descriptor && descriptor.value; }
    catch (_) { return undefined; }
  }
  function method(value, key) {
    for (var level = 0; object(value) && level < 5; level++) {
      try {
        var descriptor = Object.getOwnPropertyDescriptor(value, key);
        if (descriptor) return typeof descriptor.value === 'function' ? descriptor.value : null;
        value = Object.getPrototypeOf(value);
      } catch (_) { return null; }
    }
    return null;
  }
  function compatible(service) { return !!method(service, 'observeChanges'); }

  // Finds coreServices.commandChangeReportingService through React provider
  // props only (bounded walk, no message stores or rendered text).
  function discover(document) {
    var container = document.getElementById('app'); if (!container) return null;
    var stack = [], fibers = new WeakSet(), contexts = new WeakSet(), inspected = 0, found = null;
    try {
      Object.getOwnPropertyNames(container).forEach(function (key) {
        if (key.startsWith('__reactContainer$') || key.startsWith('__reactFiber$')) stack.push(own(container, key));
      });
    } catch (_) { return null; }
    var legacy = own(own(container, '_reactRootContainer'), '_internalRoot');
    stack.push(own(legacy, 'current'));
    var element = own(own(own(own(own(legacy, 'current'), 'updateQueue'), 'baseState'), 'element'), 'props');
    function inspect(value, depth) {
      if (found || !object(value) || contexts.has(value) || depth > 4 || inspected++ >= 3000) return;
      contexts.add(value);
      var service = own(value, 'commandChangeReportingService');
      if (compatible(service)) { found = service; return; }
      ['coreServices', 'children', 'props', 'context', 'defaultContext', 'requestContext', 'value', 'services']
        .forEach(function (key) { inspect(own(value, key), depth + 1); });
    }
    inspect(element, 0);
    for (var count = 0; stack.length && count < 3000 && !found; count++) {
      var fiber = stack.pop(); if (!object(fiber) || fibers.has(fiber)) continue; fibers.add(fiber);
      inspect(own(fiber, 'memoizedProps'), 0); inspect(own(fiber, 'pendingProps'), 0);
      stack.push(own(fiber, 'child'), own(fiber, 'sibling'), own(fiber, 'current'), own(own(fiber, 'stateNode'), 'current'));
    }
    return found;
  }

  function callerName(options) {
    var title = own(options, 'title'), text = own(options, 'text');
    var phone = /^\+?\d[\d\s().-]*$/;
    var name = typeof title === 'string' ? title.trim() : '';
    // Phone calls carry the number as title and, when known, the name as text.
    if (phone.test(name) && typeof text === 'string' && text.trim() && !phone.test(text.trim())) name = text.trim();
    return name.slice(0, MAX_CALLER);
  }

  function createAdapter(options) {
    var stats = {service_found: false, subscribed: false, discovery_attempts: 0, discovery_exhausted: false,
      ringing_events: 0, ended_events: 0, errors: 0};
    var ringing = false, subscription = null, timer = null, attempts = 0;

    function classify(event) {
      if (!object(event) || ['CommandStart', 'ScenarioMarked'].indexOf(own(event, 'type')) < 0) return null;
      var context = own(event, 'context');
      if (['internal-command-handler', 'use-command-reporting-callbacks'].indexOf(own(context, 'target')) < 0) return null;
      var command = own(context, 'entityCommand');
      if (!object(command)) return own(context, 'step') === CONNECTED_STEP ? {state: 'ended'} : null;
      var entity = own(command, 'entityOptions');
      if (!object(entity) || own(entity, 'isIncomingCall') !== true) return null;
      if (RINGING.indexOf(own(entity, 'crossClientScenarioName')) >= 0) return {state: 'ringing', caller: callerName(entity)};
      return {state: 'ended'};
    }
    function receive(event) {
      var change;
      try { change = classify(event); } catch (_) { stats.errors++; return; }
      if (!change) return;
      if (change.state === 'ringing') {
        // Call-queue toasts are sent twice while ringing; repeat to update the caller.
        ringing = true; stats.ringing_events++;
        options.notify('ringing', change.caller);
      } else if (ringing) {
        ringing = false; stats.ended_events++;
        options.notify('ended', null);
      }
    }
    function subscribe(service) {
      stats.service_found = true;
      var observe = method(service, 'observeChanges');
      var stream = Reflect.apply(observe, service, []);
      var listen = method(stream, 'subscribe');
      if (!listen) return false;
      subscription = Reflect.apply(listen, stream, [function (event) { receive(event); }]);
      stats.subscribed = true;
      return true;
    }
    function scan() {
      if (subscription) return true;
      stats.discovery_attempts++;
      try {
        var service = options.findService();
        return !!service && subscribe(service);
      } catch (_) { stats.errors++; return false; }
    }
    function stop() { if (timer !== null) { options.clearTimer(timer); timer = null; } }
    function start() {
      if (subscription || timer !== null) return;
      attempts = 0; stats.discovery_exhausted = false;
      if (scan()) return;
      timer = options.setTimer(function () {
        if (scan()) return stop();
        // Teams can take a while to build its services after sign-in.
        if (++attempts >= 60) { stats.discovery_exhausted = true; stop(); }
      }, 5000);
    }
    return {start: start, receive: receive, getStats: function () { return Object.assign({ringing: ringing}, stats); }};
  }

  return {createAdapter: createAdapter, discover: discover};
});
