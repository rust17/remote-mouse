// Injected inline before the application module so startup failures remain visible.
(function () {
    var key = 'remote-mouse-debug', query = new URLSearchParams(window.location.search).get('debug'), saved = false;
    try { saved = window.localStorage.getItem(key) === 'true'; } catch (_) {}
    var enabled = query === null ? saved : query === '1', loading = false, initialized = false, pending = [], fallback = null, origErr = null, capErr = null;

    function showFallback(msg) {
        if (!enabled) return;
        if (!fallback) {
            fallback = document.createElement('details');
            fallback.id = 'debug-fallback';
            fallback.open = true;
            fallback.style.cssText = 'position:fixed;bottom:12px;left:12px;right:12px;z-index:2147483647;padding:12px;background:#171717;color:#fff;border-radius:8px;font:12px monospace;max-height:40vh;overflow:auto';
            var title = document.createElement('summary'), out = document.createElement('pre');
            title.textContent = 'Debug / 调试信息';
            out.style.cssText = 'white-space:pre-wrap;overflow-wrap:anywhere';
            fallback.append(title, out);
            document.documentElement.appendChild(fallback);
        }
        fallback.lastChild.textContent = msg + '\n\n' + pending.join('\n\n');
    }

    function record(msg) {
        if (!enabled) return;
        if (initialized) window.eruda.get('console').error(msg);
        else {
            pending.push(msg);
            if (pending.length > 50) pending.shift();
            if (fallback) showFallback('Eruda unavailable / 调试控制台不可用');
        }
    }

    window.addEventListener('error', function (e) {
        if (e.target && e.target !== window) {
            var res = e.target.src || e.target.href;
            if (res) record('Resource failed to load: ' + res);
        } else record(e.error && e.error.stack || e.message + '\n' + e.filename + ':' + e.lineno);
    }, true);
    window.addEventListener('unhandledrejection', function (e) { record(e.reason && e.reason.stack || String(e.reason)); });

    function initialize() {
        if (!enabled || initialized) return;
        try {
            window.eruda.init({ tool: ['console', 'network', 'info'], useShadowDom: true });
            window.eruda.get('console').config.set('catchGlobalErr', false);
            initialized = true;
            if (fallback) { fallback.remove(); fallback = null; }
            pending.forEach(function (m) { window.eruda.get('console').error(m); });
            pending = [];
        } catch (err) {
            try { window.eruda.destroy(); } catch (_) {}
            showFallback('Eruda failed to start: ' + (err && err.stack || String(err)));
        }
    }

    function load() {
        if (!capErr) {
            origErr = window.console.error;
            var orig = origErr;
            capErr = function () {
                if (enabled && !initialized) record(Array.prototype.map.call(arguments, function (v) { return v && v.stack || String(v); }).join(' '));
                return orig.apply(window.console, arguments);
            };
            window.console.error = capErr;
        }
        if (window.eruda) return initialize();
        if (loading) return;
        loading = true;
        var script = document.createElement('script');
        script.src = '/debug/eruda.js';
        var fail = function () { loading = false; script.remove(); showFallback('Eruda failed to load / 调试控制台加载失败'); };
        script.onload = function () { loading = false; window.eruda ? initialize() : fail(); };
        script.onerror = fail;
        document.head.appendChild(script);
    }

    window.remoteMouseDebug = {
        isEnabled: function () { return enabled; },
        setEnabled: function (value) {
            enabled = value;
            try { window.localStorage.setItem(key, String(value)); } catch (_) {}
            try { var u = new URL(window.location.href); u.searchParams.delete('debug'); window.history.replaceState(window.history.state, '', u); } catch (_) {}
            if (enabled) load();
            else {
                if (initialized) window.eruda.destroy();
                if (window.console.error === capErr) window.console.error = origErr;
                capErr = origErr = null; initialized = false; pending = [];
                if (fallback) { fallback.remove(); fallback = null; }
            }
        }
    };
    if (enabled) load();
})();
