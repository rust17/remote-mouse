import { OP_MOVE, OP_CLICK, OP_SCROLL, OP_DRAG, OP_TEXT, OP_KEY_ACTION } from './core/protocol';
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

const $ = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;
const encoder = new TextEncoder();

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
        const isIOS = /iPhone|iPad|iPod/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
        const standalone = (navigator as Navigator & { standalone?: boolean }).standalone === true || window.matchMedia('(display-mode: standalone)').matches;
        document.documentElement.classList.toggle('ios-standalone', isIOS && standalone);

        if (window.visualViewport) {
            const updateViewport = () => {
                const vh = window.visualViewport!.height;
                document.body.style.height = `${vh}px`;
                const open = vh < window.innerHeight * 0.85;
                document.body.classList.toggle('keyboard-open', open);
                document.documentElement.classList.toggle('keyboard-open', open);
                window.scrollTo(0, 0);
            };
            window.visualViewport.addEventListener('resize', updateViewport);
            updateViewport();
        }

        const app = $('app');
        this.statusBar = new StatusBar($('status-indicator'));
        const url = `${window.location.protocol === 'https:' ? 'wss:' : 'ws:'}//${window.location.host}/ws`;

        this.transport = new Transport({
            onStateChange: (state, text) => {
                this.statusBar.update(text, state);
                this.media?.setConnected(state === 'connected');
                if (state !== 'connected') { this.touchpad?.resetState(); this.scrollStrip?.resetState(); }
            },
            onMessage: data => this.media?.receive(data)
        });

        this.touchpad = new TouchpadHandler($('touchpad'), {
            onMove: (dx, dy) => this.sendMove(dx, dy),
            onClick: button => this.sendClick(button),
            onScroll: (sx, sy) => this.sendScroll(sx, sy),
            onDrag: active => this.sendDrag(active ? 1 : 0)
        });

        this.scrollStrip = new ScrollStripHandler($('scroll-strip'), { onScroll: (sx, sy) => this.sendScroll(sx, sy) });

        this.keyboard = new KeyboardHandler(
            $<HTMLInputElement>('keyboard-input'), $('btn-keyboard'), $('controls-area'),
            { onText: text => this.sendText(text), onKeyAction: (key, mask) => this.sendKeyAction(key, mask) },
            this.haptics,
            {
                panel: $('input-panel'), composer: $('composer'), draft: $<HTMLInputElement>('draft-input'),
                send: $<HTMLButtonElement>('btn-send'), feedback: $('input-feedback'),
                modeButtons: document.querySelectorAll<HTMLButtonElement>('[data-input-mode]')
            }
        );

        this.media = new MediaControls(app, data => this.transport.send(data), () => this.keyboard.restoreFocus(), this.haptics);

        new ControlModeController(app, mode => {
            this.touchpad.setMode(mode);
            this.media.setMode(mode);
            this.scrollStrip.resetState();
            this.keyboard.resetModifiers();
            this.keyboard.close();
        }, () => this.keyboard.restoreFocus());

        const rateMonitorEl = $('rate-monitor'), ratePpsEl = $('rate-pps'), rateBpsEl = $('rate-bps');
        new SettingsManager(
            $('settings-modal'), $('btn-settings'), $('btn-close-settings'),
            $<HTMLInputElement>('sensitivity-slider'), $('sensitivity-value'),
            $<HTMLInputElement>('scroll-sensitivity-slider'), $('scroll-sensitivity-value'),
            $<HTMLInputElement>('theme-toggle'), $<HTMLInputElement>('scroll-pos-toggle'),
            $<HTMLInputElement>('rate-monitor-toggle'), $<HTMLSelectElement>('lang-select'),
            val => this.touchpad.setSensitivity(val),
            val => { this.touchpad.setScrollSensitivity(val); this.scrollStrip.setSensitivity(val); },
            enabled => {
                rateMonitorEl.classList.toggle('hidden', !enabled);
                if (enabled && !this.rateMonitorTimer) {
                    this.rateMonitorTimer = window.setInterval(() => {
                        const { packetsSent, bytesSent } = this.transport.getMetrics();
                        ratePpsEl.textContent = String(packetsSent);
                        rateBpsEl.textContent = this.formatBytes(bytesSent);
                    }, 1000);
                } else if (!enabled && this.rateMonitorTimer) {
                    clearInterval(this.rateMonitorTimer);
                    this.rateMonitorTimer = null;
                }
                fetch(`/api/settings/tray/rate?enabled=${enabled}`, { method: 'POST' }).catch(e => console.error('Failed to update server tray rate', e));
            },
            {
                onOpen: () => { this.touchpad.resetState(); this.scrollStrip.resetState(); this.keyboard.close(); this.keyboard.suspendFocus(); },
                onClose: () => this.keyboard.resumeFocus()
            }
        );

        this.transport.connect(url);
        let suspended = false;
        const suspend = () => { suspended = true; this.media.endResume(); };
        const resume = () => {
            if (!suspended || document.hidden) return;
            suspended = false;
            this.media.beginResume();
            this.transport.resume(url, () => this.media.probe(() => this.transport.connect(url)));
        };
        document.addEventListener('visibilitychange', () => document.hidden ? suspend() : resume());
        window.addEventListener('pagehide', suspend);
        window.addEventListener('pageshow', e => { if (e.persisted) resume(); });

        installNativeHapticTargets(app);
        document.addEventListener('click', e => {
            const target = e.target as HTMLElement;
            if (!target.closest('.native-haptic-target, .native-haptic-switch') && target.closest('button, input[type="checkbox"], input[type="range"]')) {
                this.haptics.trigger('light');
            }
        });
    }

    private formatBytes(bytes: number): string {
        if (bytes === 0) return '0 B';
        const i = bytes > 0 ? Math.floor(Math.log(bytes) / Math.log(1024)) : 0;
        return `${parseFloat((bytes / 1024 ** i).toFixed(1))} ${['B', 'KB/s', 'MB/s'][i]}`;
    }

    private sendMove(dx: number, dy: number) {
        this.moveView.setUint8(0, OP_MOVE);
        this.moveView.setInt16(1, dx, false);
        this.moveView.setInt16(3, dy, false);
        this.transport.send(this.moveBuffer);
    }

    private sendClick(button: number) {
        this.haptics.trigger('medium');
        const mask = this.keyboard.getActiveModifiers();
        this.transport.send(new Uint8Array([OP_CLICK, button, mask]).buffer);
        if (mask) this.keyboard.resetModifiers();
    }

    private sendScroll(sx: number, sy: number) {
        const buf = new ArrayBuffer(5), view = new DataView(buf);
        view.setUint8(0, OP_SCROLL); view.setInt16(1, sx, false); view.setInt16(3, sy, false);
        this.transport.send(buf);
    }

    private sendDrag(state: number) {
        $('app').classList.toggle('dragging', state === 1);
        this.transport.send(new Uint8Array([OP_DRAG, state]).buffer);
    }

    private sendText(text: string) {
        if (!text) return false;
        const bytes = encoder.encode(text), buf = new Uint8Array(1 + bytes.length);
        buf[0] = OP_TEXT; buf.set(bytes, 1);
        return this.transport.send(buf.buffer);
    }

    private sendKeyAction(keyName: string, modifierMask = 0) {
        const bytes = encoder.encode(keyName), buf = new Uint8Array(2 + bytes.length);
        buf[0] = OP_KEY_ACTION; buf[1] = modifierMask; buf.set(bytes, 2);
        this.transport.send(buf.buffer);
    }
}

new RemoteMouseApp();
