import {
    OP_MOVE, OP_CLICK, OP_SCROLL, OP_DRAG, OP_TEXT, OP_KEY_ACTION
} from './core/protocol';
import { Transport } from './core/transport';
import { TouchpadHandler } from './input/touchpad';
import { ScrollStripHandler } from './input/scroll-strip';
import { KeyboardHandler } from './input/keyboard';
import { StatusBar } from './ui/status-bar';
import { SettingsManager } from './ui/settings';
import { MediaControls } from './ui/media-controls';
import { ControlModeController } from './ui/control-mode';
import { installNativeHapticTargets } from './ui/native-haptics';
import { WebHaptics } from 'web-haptics';

class RemoteMouseApp {
    private transport: Transport;
    private touchpad: TouchpadHandler;
    private scrollStrip: ScrollStripHandler;
    private keyboard: KeyboardHandler;
    private media: MediaControls;
    private statusBar: StatusBar;
    private haptics = new WebHaptics();
    private moveBuffer = new ArrayBuffer(5);
    private moveView = new DataView(this.moveBuffer);
    private rateMonitorTimer: number | null = null;

    constructor() {
        const isIOS = /iPhone|iPad|iPod/.test(navigator.userAgent)
            || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
        const standalone = (navigator as Navigator & { standalone?: boolean }).standalone === true
            || window.matchMedia('(display-mode: standalone)').matches;
        document.documentElement.classList.toggle('ios-standalone', isIOS && standalone);

        if (window.visualViewport) {
            const updateViewport = () => {
                const vh = window.visualViewport!.height;
                document.body.style.height = `${vh}px`;

                // If viewport is significantly smaller than window height, keyboard is likely open
                if (vh < window.innerHeight * 0.85) {
                    document.body.classList.add('keyboard-open');
                    document.documentElement.classList.add('keyboard-open');
                } else {
                    document.body.classList.remove('keyboard-open');
                    document.documentElement.classList.remove('keyboard-open');
                }

                window.scrollTo(0, 0);
            };
            window.visualViewport.addEventListener('resize', updateViewport);
            updateViewport();
        }

        // 1. UI Elements
        this.statusBar = new StatusBar(document.getElementById('status-indicator')!);

        // 2. Transport
        const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
        const url = `${protocol}//${window.location.host}/ws`;

        this.transport = new Transport({
            onStateChange: (state, text) => {
                this.statusBar.update(text, state);
                this.media?.setConnected(state === 'connected');
                if (state !== 'connected') {
                    this.touchpad?.resetState();
                    this.scrollStrip?.resetState();
                }
            },
            onMessage: data => this.media?.receive(data)
        });

        // 3. Touchpad
        this.touchpad = new TouchpadHandler(
            document.getElementById('touchpad')!,
            {
                onMove: (dx, dy) => this.sendMove(dx, dy),
                onClick: (button) => this.sendClick(button), // Button is already 1 or 2 from Handler
                onScroll: (sx, sy) => this.sendScroll(sx, sy),
                onDrag: (active) => this.sendDrag(active ? 1 : 0)
            }
        );

        // 4. Scroll Strip
        this.scrollStrip = new ScrollStripHandler(
            document.getElementById('scroll-strip')!,
            {
                onScroll: (sx, sy) => this.sendScroll(sx, sy)
            }
        );

        // 5. Keyboard
        this.keyboard = new KeyboardHandler(
            document.getElementById('keyboard-input')! as HTMLInputElement,
            document.getElementById('btn-keyboard')!,
            document.getElementById('controls-area')!,
            {
                onText: (text) => this.sendText(text),
                onKeyAction: (key, modifierMask) => this.sendKeyAction(key, modifierMask)
            },
            this.haptics,
            {
                panel: document.getElementById('input-panel')!,
                composer: document.getElementById('composer')!,
                draft: document.getElementById('draft-input')! as HTMLInputElement,
                send: document.getElementById('btn-send')! as HTMLButtonElement,
                feedback: document.getElementById('input-feedback')!,
                modeButtons: document.querySelectorAll<HTMLButtonElement>('[data-input-mode]')
            }
        );

        this.media = new MediaControls(document.getElementById('app')!,
            data => this.transport.send(data), () => this.keyboard.restoreFocus());

        new ControlModeController(document.getElementById('app')!, mode => {
            this.touchpad.setMode(mode);
            this.media.setMode(mode);
            this.scrollStrip.resetState();
            this.keyboard.resetModifiers();
            this.keyboard.close();
        }, () => this.keyboard.restoreFocus());

        // 6. Settings
        const rateMonitorEl = document.getElementById('rate-monitor')!;
        const ratePpsEl = document.getElementById('rate-pps')!;
        const rateBpsEl = document.getElementById('rate-bps')!;

        new SettingsManager(
            document.getElementById('settings-modal')!,
            document.getElementById('btn-settings')!,
            document.getElementById('btn-close-settings')!,
            document.getElementById('sensitivity-slider')! as HTMLInputElement,
            document.getElementById('sensitivity-value')!,
            document.getElementById('scroll-sensitivity-slider')! as HTMLInputElement,
            document.getElementById('scroll-sensitivity-value')!,
            document.getElementById('theme-toggle')! as HTMLInputElement,
            document.getElementById('scroll-pos-toggle')! as HTMLInputElement,
            document.getElementById('rate-monitor-toggle')! as HTMLInputElement,
            document.getElementById('lang-select')! as HTMLSelectElement,
            (val) => this.touchpad.setSensitivity(val),
            (val) => {
                this.touchpad.setScrollSensitivity(val);
                this.scrollStrip.setSensitivity(val);
            },
            (enabled) => {
                // Client-side rate monitor
                if (enabled) {
                    rateMonitorEl.classList.remove('hidden');
                    if (!this.rateMonitorTimer) {
                        this.rateMonitorTimer = window.setInterval(() => {
                            const { packetsSent, bytesSent } = this.transport.getMetrics();
                            ratePpsEl.textContent = packetsSent.toString();
                            rateBpsEl.textContent = this.formatBytes(bytesSent);
                        }, 1000);
                    }
                } else {
                    rateMonitorEl.classList.add('hidden');
                    if (this.rateMonitorTimer) {
                        clearInterval(this.rateMonitorTimer);
                        this.rateMonitorTimer = null;
                    }
                }

                // Server-side tray rate
                fetch(`/api/settings/tray/rate?enabled=${enabled ? 'true' : 'false'}`, {
                    method: 'POST'
                }).catch(e => console.error('Failed to update server tray rate', e));
            },
            {
                onOpen: () => {
                    this.touchpad.resetState();
                    this.scrollStrip.resetState();
                    this.keyboard.close();
                    this.keyboard.suspendFocus();
                },
                onClose: () => this.keyboard.resumeFocus()
            }
        );

        // Connect
        this.transport.connect(url);
        let suspended = false;
        const suspend = () => {
            suspended = true;
            this.media.endResume();
        };
        const resume = () => {
            if (!suspended || document.hidden) return;
            suspended = false;
            this.media.beginResume();
            this.transport.resume(url, () => this.media.probe(() => this.transport.connect(url)));
        };
        document.addEventListener('visibilitychange', () => document.hidden ? suspend() : resume());
        window.addEventListener('pagehide', suspend);
        window.addEventListener('pageshow', event => { if (event.persisted) resume(); });

        installNativeHapticTargets(document.getElementById('app')!);

        // Global haptic feedback for buttons and interactive inputs
        document.addEventListener('click', (e) => {
            const target = e.target as HTMLElement;
            if (target.closest('.native-haptic-target, .native-haptic-switch')) return;
            if (target.closest('button') || target.closest('input[type="checkbox"]') || target.closest('input[type="range"]')) {
                this.haptics.trigger('light');
            }
        });
    }

    private formatBytes(bytes: number): string {
        if (bytes === 0) return '0 B';
        const k = 1024;
        const sizes = ['B', 'KB/s', 'MB/s'];
        const i = bytes > 0 ? Math.floor(Math.log(bytes) / Math.log(k)) : 0;
        const val = parseFloat((bytes / Math.pow(k, i)).toFixed(1));
        return val + ' ' + (i === 0 ? 'B' : sizes[i]);
    }

    // --- Encoding Helpers ---

    private sendMove(dx: number, dy: number) {
        this.moveView.setUint8(0, OP_MOVE);
        this.moveView.setInt16(1, dx, false);
        this.moveView.setInt16(3, dy, false);
        this.transport.send(this.moveBuffer);
    }

    private sendClick(button: number) {
        this.haptics.trigger('medium');
        // [OpCode] [Button] [ModifierMask]
        const mask = this.keyboard.getActiveModifiers();
        const buffer = new ArrayBuffer(3);
        const view = new DataView(buffer);
        view.setUint8(0, OP_CLICK);
        view.setUint8(1, button);
        view.setUint8(2, mask);
        this.transport.send(buffer);

        if (mask !== 0) {
            this.keyboard.resetModifiers();
        }
    }

    private sendScroll(sx: number, sy: number) {
        const buffer = new ArrayBuffer(5);
        const view = new DataView(buffer);
        view.setUint8(0, OP_SCROLL);
        view.setInt16(1, sx, false);
        view.setInt16(3, sy, false);
        this.transport.send(buffer);
    }

    private sendDrag(state: number) {
        document.getElementById('app')!.classList.toggle('dragging', state === 1);
        const buffer = new ArrayBuffer(2);
        const view = new DataView(buffer);
        view.setUint8(0, OP_DRAG);
        view.setUint8(1, state);
        this.transport.send(buffer);
    }

    private sendText(text: string) {
        if (!text) return false;
        const encoder = new TextEncoder();
        const textBytes = encoder.encode(text);
        const buffer = new Uint8Array(1 + textBytes.length);
        buffer[0] = OP_TEXT;
        buffer.set(textBytes, 1);
        return this.transport.send(buffer.buffer);
    }

    private sendKeyAction(keyName: string, modifierMask: number = 0) {
        const encoder = new TextEncoder();
        const keyBytes = encoder.encode(keyName);
        const buffer = new Uint8Array(2 + keyBytes.length);
        buffer[0] = OP_KEY_ACTION;
        buffer[1] = modifierMask;
        buffer.set(keyBytes, 2);
        this.transport.send(buffer.buffer);
    }
}

new RemoteMouseApp();
