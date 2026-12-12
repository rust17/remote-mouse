import type { ControlMode } from '../input/touchpad';

export class ControlModeController {
    private mode: ControlMode;
    private app: HTMLElement;
    private onChange: (mode: ControlMode) => void;

    constructor(app: HTMLElement, onChange: (mode: ControlMode) => void, keepFocus: () => void) {
        this.app = app;
        this.onChange = onChange;
        this.mode = this.modeFromURL();
        this.render();
        onChange(this.mode);
        app.querySelectorAll<HTMLButtonElement>('#mode-switch [data-mode]').forEach(btn => {
            btn.addEventListener('pointerdown', e => { if (!(e.target as HTMLElement).classList.contains('native-haptic-switch')) e.preventDefault(); });
            btn.addEventListener('click', () => {
                if (btn.dataset.mode === 'computer' || btn.dataset.mode === 'tv') this.setMode(btn.dataset.mode, true);
                keepFocus();
            });
        });
        window.addEventListener('popstate', () => { this.setMode(this.modeFromURL()); keepFocus(); });
    }

    private modeFromURL(): ControlMode { return new URLSearchParams(window.location.search).get('mode') === 'tv' ? 'tv' : 'computer'; }

    private setMode(mode: ControlMode, updateURL = false) {
        if (mode === this.mode) return;
        this.mode = mode;
        this.onChange(mode);
        this.render();
        if (updateURL) {
            const url = new URL(window.location.href);
            url.searchParams.set('mode', mode);
            window.history.replaceState(null, '', url);
        }
    }

    private render() {
        this.app.dataset.mode = this.mode;
        this.app.querySelectorAll<HTMLButtonElement>('#mode-switch [data-mode]').forEach(b => b.setAttribute('aria-pressed', String(b.dataset.mode === this.mode)));
        this.app.querySelector<HTMLElement>('#fn-panel')!.hidden = this.mode !== 'computer';
        this.app.querySelector<HTMLElement>('#media-panel')!.hidden = this.mode !== 'tv';
        this.app.querySelector<HTMLElement>('#btn-fullscreen')!.hidden = this.mode !== 'tv';
    }
}
