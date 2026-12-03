import html from '../index.html?raw';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('web-haptics', () => ({
    WebHaptics: class { trigger = vi.fn(); }
}));

describe('startup with unavailable preference storage', () => {
    const get = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id)! as T;
    let socket: { readyState: number; onopen?: () => void; onclose?: () => void; onmessage?: (event: { data: string }) => void; close: ReturnType<typeof vi.fn>; send: ReturnType<typeof vi.fn> };
    let connect: ReturnType<typeof vi.fn>;
    let windowListeners: ReturnType<typeof vi.spyOn>;
    let documentListeners: ReturnType<typeof vi.spyOn>;

    beforeEach(() => {
        vi.resetModules();
        vi.useFakeTimers();
        localStorage.clear();
        document.body.innerHTML = html;
        document.body.className = '';
        document.documentElement.className = '';
        window.history.replaceState(null, '', '/');
        windowListeners = vi.spyOn(window, 'addEventListener');
        documentListeners = vi.spyOn(document, 'addEventListener');
        vi.stubGlobal('matchMedia', vi.fn(() => ({ matches: false })));
        vi.stubGlobal('fetch', vi.fn(() => Promise.resolve({})));

        connect = vi.fn();
        vi.stubGlobal('WebSocket', class {
            static OPEN = 1;
            constructor(url: string) {
                connect(url);
                socket = { readyState: 0, send: vi.fn(), close: vi.fn() };
                return socket;
            }
        });
    });

    afterEach(() => {
        for (const [type, listener, options] of windowListeners.mock.calls) {
            window.removeEventListener(type, listener, options);
        }
        for (const [type, listener, options] of documentListeners.mock.calls) {
            document.removeEventListener(type, listener, options);
        }
        vi.restoreAllMocks();
        vi.unstubAllGlobals();
        vi.useRealTimers();
        document.body.innerHTML = '';
        document.body.className = '';
        document.documentElement.className = '';
    });

    const boot = async () => {
        await import('../src/main');
        expect(connect).toHaveBeenCalledExactlyOnceWith(`ws://${window.location.host}/ws`);
        socket.readyState = 1;
        socket.onopen!();
        expect(get('status-indicator').classList.contains('status-connected')).toBe(true);
    };

    it.each(['healthy', 'closed', 'silent', 'late close', 'timeout', 'locked again'] as const)(
        'handles the first pause after waking with a %s connection', async scenario => {
            await boot();
            get('mode-tv').click();
            const snapshot = (queryId: number) => socket.onmessage!({ data: JSON.stringify({
                type: 'media_snapshot', version: 1, revision: queryId, queryId,
                capabilities: ['play_pause'], unavailable: {},
                state: { playing: null, fullscreen: null, volume: null, muted: null }
            }) });
            snapshot(1);
            const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
            document.dispatchEvent(new Event('visibilitychange'));
            const old = socket;
            if (scenario === 'closed') socket.onclose!();
            hidden.mockReturnValue(false);
            document.dispatchEvent(new Event('visibilitychange'));
            window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
            const pause = document.querySelector<HTMLButtonElement>('[data-media="play_pause"]')!;
            expect(pause.disabled).toBe(false);
            pause.click();
            pause.click();
            const actions = () => [...new Set([old, socket])].flatMap(s => s.send.mock.calls)
                .map(([frame]) => new Uint8Array(frame)).filter(frame => frame[0] === 7);
            expect(actions()).toHaveLength(0);
            if (scenario === 'healthy') {
                snapshot(old.send.mock.calls.filter(([frame]) => new Uint8Array(frame)[0] === 8).length);
                vi.advanceTimersByTime(300);
                expect(connect).toHaveBeenCalledTimes(1);
            } else {
                if (scenario === 'late close') old.onclose!();
                if (scenario !== 'closed' && scenario !== 'late close') vi.advanceTimersByTime(250);
                expect(connect).toHaveBeenCalledTimes(2);
                if (scenario === 'timeout') {
                    vi.advanceTimersByTime(1500);
                    expect(get('media-unavailable').textContent).toContain('未发送');
                }
                if (scenario === 'locked again') {
                    hidden.mockReturnValue(true);
                    document.dispatchEvent(new Event('visibilitychange'));
                }
                socket.readyState = 1;
                socket.onopen!();
                snapshot(1);
            }
            vi.advanceTimersByTime(3100);
            expect(actions().map(frame => frame[1])).toEqual(
                scenario === 'timeout' || scenario === 'locked again' ? [] : [2]);
        }
    );

    it.each(['computer', 'tv'])('%s mode sends only press, move and release for a second-touch drag', async mode => {
        await boot();
        get(`mode-${mode}`).click();
        socket.send.mockClear();
        const inputPackets = () => socket.send.mock.calls
            .map(([buffer]) => new Uint8Array(buffer)).filter(packet => packet[0]! <= 4);
        const pad = get('touchpad');
        const pointer = (type: string, x: number) => pad.dispatchEvent(new PointerEvent(type, {
            pointerId: 1, clientX: x, clientY: 100, bubbles: true
        }));
        pointer('pointerdown', 100);
        pointer('pointerup', 100);
        vi.advanceTimersByTime(100);
        expect(inputPackets()).toEqual([]);
        pointer('pointerdown', 100);
        vi.advanceTimersByTime(1000);
        expect(inputPackets()).toEqual([]);
        pointer('pointermove', 110);
        pointer('pointerup', 110);
        vi.advanceTimersByTime(1000);
        const packets = inputPackets();
        // A click packet before the press would turn it into a Windows double-click.
        expect(packets.map(packet => packet[0])).toEqual([4, 1, 4]);
        expect([...packets[0]!]).toEqual([4, 1]);
        expect([...packets[2]!]).toEqual([4, 0]);
        expect(get('app').classList.contains('dragging')).toBe(false);
    });

    it.each(['access', 'read', 'write'] as const)('keeps controls working when storage %s throws', async failure => {
        if (failure === 'access') {
            vi.spyOn(window, 'localStorage', 'get').mockImplementation(() => {
                throw new DOMException('Access denied', 'SecurityError');
            });
        } else {
            vi.spyOn(Storage.prototype, failure === 'read' ? 'getItem' : 'setItem')
                .mockImplementation(() => {
                    throw new DOMException('Storage unavailable', failure === 'write' ? 'QuotaExceededError' : 'SecurityError');
                });
        }

        await boot();
        expect(get<HTMLSelectElement>('lang-select').value).toBe('zh');
        expect(get<HTMLInputElement>('theme-toggle').checked).toBe(false);
        expect(get('composer').hidden).toBe(true);

        get('btn-keyboard').click();
        expect(get('input-panel').hidden).toBe(false);
        get('btn-settings').click();
        expect(get('settings-modal').classList.contains('hidden')).toBe(false);

        const sensitivity = get<HTMLInputElement>('sensitivity-slider');
        sensitivity.value = '3';
        sensitivity.dispatchEvent(new Event('input'));
        sensitivity.dispatchEvent(new Event('change'));
        expect(get('sensitivity-value').textContent).toBe('3');
        get('theme-toggle').click();
        expect(document.body.classList.contains('light-mode')).toBe(true);
        get('scroll-pos-toggle').click();
        expect(document.body.classList.contains('scroll-right')).toBe(true);
        get('rate-monitor-toggle').click();
        expect(get('rate-monitor').classList.contains('hidden')).toBe(false);

        const language = get<HTMLSelectElement>('lang-select');
        language.value = 'en';
        language.dispatchEvent(new Event('change'));
        expect(document.documentElement.lang).toBe('en');
        expect(get('settings-title').textContent).toBe('Settings');

        document.querySelector<HTMLButtonElement>('[data-input-mode="draft"]')!.click();
        expect(get('composer').hidden).toBe(false);
        get('btn-close-settings').click();
        get('btn-keyboard').click();
        const draft = get<HTMLInputElement>('draft-input');
        draft.value = 'Hello';
        socket.send.mockClear();
        get('btn-send').click();
        expect(socket.send).toHaveBeenCalledOnce();
        const packet = new Uint8Array(socket.send.mock.calls[0][0]);
        expect(new TextDecoder().decode(packet.subarray(1))).toBe('Hello');
        expect(draft.value).toBe('');
    });

    it('restores and saves preferences when storage is available', async () => {
        localStorage.setItem('remote-mouse-lang', 'en');
        localStorage.setItem('remote-mouse-theme', 'light');
        localStorage.setItem('remote-mouse-input-mode', 'draft');
        localStorage.setItem('remote-mouse-sensitivity', '3');
        await boot();
        expect(document.documentElement.lang).toBe('en');
        expect(document.body.classList.contains('light-mode')).toBe(true);
        expect(get('composer').hidden).toBe(false);
        expect(get('sensitivity-value').textContent).toBe('3');

        get('theme-toggle').click();
        document.querySelector<HTMLButtonElement>('[data-input-mode="realtime"]')!.click();
        expect(localStorage.getItem('remote-mouse-theme')).toBe('dark');
        expect(localStorage.getItem('remote-mouse-input-mode')).toBe('realtime');
    });
});
