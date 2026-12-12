import { ConnectionStatus, allConnectionStatuses } from '../core/protocol';
import { i18n } from '../core/i18n';

export class StatusBar {
    private indicatorEl: HTMLElement;
    private textEl: HTMLElement;
    private currentKey = 'status.connecting';

    constructor(indicatorEl: HTMLElement) {
        this.indicatorEl = indicatorEl;
        this.textEl = indicatorEl.querySelector('.status-text')!;
        this.updateDOM();
    }

    public update(key: string, status: ConnectionStatus) {
        this.currentKey = key;
        this.updateDOM();
        this.indicatorEl.classList.remove(...allConnectionStatuses.map(s => `status-${s}`));
        this.indicatorEl.classList.add(`status-${status}`);
    }

    private updateDOM() {
        const text = i18n.t(this.currentKey as Parameters<typeof i18n.t>[0]);
        this.textEl.textContent = text;
        this.textEl.setAttribute('data-i18n', this.currentKey);
        this.indicatorEl.setAttribute('aria-label', text);
        this.indicatorEl.setAttribute('data-i18n-aria', this.currentKey);
    }
}
