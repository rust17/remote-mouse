import { readPreference, writePreference } from '../core/preferences';
import { i18n } from '../core/i18n';
import { installDebugToggle } from './debug';

export class SettingsManager {
    constructor(
        modal: HTMLElement, openBtn: HTMLElement, closeBtn: HTMLElement,
        slider: HTMLInputElement, label: HTMLElement,
        scrollSlider: HTMLInputElement, scrollLabel: HTMLElement,
        themeToggle: HTMLInputElement, scrollPosToggle: HTMLInputElement,
        rateMonitorToggle: HTMLInputElement, langSelect: HTMLSelectElement,
        onSensitivityChange: (val: number) => void,
        onScrollSensitivityChange: (val: number) => void,
        onRateMonitorChange: (enabled: boolean) => void,
        lifecycle: { onOpen?: () => void; onClose?: () => void } = {}
    ) {
        const bindSlider = (el: HTMLInputElement, out: HTMLElement, key: string, cb: (v: number) => void) => {
            const saved = readPreference(key);
            if (saved) { el.value = saved; out.textContent = saved; cb(parseFloat(saved)); }
            el.addEventListener('input', () => { out.textContent = el.value; cb(parseFloat(el.value)); });
            el.addEventListener('change', () => writePreference(key, el.value));
        };
        const bindToggle = (el: HTMLInputElement, key: string, onVal: string, offVal: string, apply: (on: boolean) => void) => {
            if (readPreference(key) === onVal) { el.checked = true; apply(true); }
            el.addEventListener('change', () => { apply(el.checked); writePreference(key, el.checked ? onVal : offVal); });
        };

        langSelect.value = i18n.getLanguage();
        i18n.updateDOM();
        installDebugToggle(modal.querySelector<HTMLInputElement>('#debug-toggle')!);

        bindSlider(slider, label, 'remote-mouse-sensitivity', onSensitivityChange);
        bindSlider(scrollSlider, scrollLabel, 'remote-mouse-scroll-sensitivity', onScrollSensitivityChange);
        bindToggle(themeToggle, 'remote-mouse-theme', 'light', 'dark', on => {
            document.body.classList.toggle('light-mode', on);
            document.documentElement.classList.toggle('light-mode', on);
        });
        bindToggle(scrollPosToggle, 'remote-mouse-scroll-pos', 'right', 'left', on => document.body.classList.toggle('scroll-right', on));
        bindToggle(rateMonitorToggle, 'remote-mouse-rate-monitor', 'true', 'false', onRateMonitorChange);
        langSelect.addEventListener('change', () => i18n.setLanguage(langSelect.value as 'zh' | 'en'));

        let restoreFocus = true;
        const onPointer = () => { restoreFocus = false; };
        openBtn.parentElement?.addEventListener('pointerdown', onPointer, true);
        modal.addEventListener('pointerdown', onPointer, true);
        openBtn.addEventListener('keydown', () => { restoreFocus = true; });
        openBtn.addEventListener('click', () => {
            lifecycle.onOpen?.();
            modal.classList.remove('hidden');
            closeBtn.focus({ preventScroll: true });
        });

        const close = () => {
            modal.classList.add('hidden');
            if (restoreFocus) openBtn.focus({ preventScroll: true });
            else if (document.activeElement instanceof HTMLElement && modal.contains(document.activeElement)) document.activeElement.blur();
            lifecycle.onClose?.();
        };
        closeBtn.addEventListener('click', close);
        modal.addEventListener('click', e => { if (e.target === modal) close(); });
        modal.addEventListener('keydown', e => {
            restoreFocus = true;
            if (e.key === 'Escape') { e.preventDefault(); close(); }
            if (e.key === 'Tab') {
                const items = Array.from(modal.querySelectorAll<HTMLElement>('button:not(:disabled), input, select'))
                    .filter(el => !el.classList.contains('native-haptic-switch') && el.tabIndex >= 0);
                if (e.shiftKey && document.activeElement === items[0]) { e.preventDefault(); items.at(-1)?.focus(); }
                else if (!e.shiftKey && document.activeElement === items.at(-1)) { e.preventDefault(); items[0]?.focus(); }
            }
        });
    }
}
