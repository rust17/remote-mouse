import { readPreference, writePreference } from './preferences';
import { zh } from '../lang/zh';
import type { TranslationKeys } from '../lang/zh';
import { en } from '../lang/en';

type Language = 'zh' | 'en';
type TranslationKey = { [G in keyof TranslationKeys]: `${G}.${keyof TranslationKeys[G] & string}` }[keyof TranslationKeys];

class I18nManager {
    private currentLang: Language = 'zh';
    private translations: Record<Language, TranslationKeys> = { zh, en };

    constructor() {
        const saved = readPreference('remote-mouse-lang');
        if (saved === 'zh' || saved === 'en') this.currentLang = saved;
    }

    public setLanguage(lang: Language) {
        this.currentLang = lang;
        writePreference('remote-mouse-lang', lang);
        this.updateDOM();
    }

    public getLanguage(): Language { return this.currentLang; }

    public t(key: TranslationKey): string {
        const [group, name] = key.split('.');
        return (this.translations[this.currentLang] as Record<string, Record<string, string>>)[group]?.[name] ?? key;
    }

    public updateDOM() {
        document.documentElement.lang = this.currentLang === 'zh' ? 'zh-CN' : 'en';
        const apply = (attr: string, set: (el: Element, text: string) => void) => {
            document.querySelectorAll(`[${attr}]`).forEach(el => {
                const key = el.getAttribute(attr);
                if (key) { const text = this.t(key as TranslationKey); if (text) set(el, text); }
            });
        };
        apply('data-i18n', (el, text) => { el.textContent = text; });
        apply('data-i18n-title', (el, text) => { (el as HTMLElement).title = text; });
        apply('data-i18n-aria', (el, text) => el.setAttribute('aria-label', text));
    }
}

export const i18n = new I18nManager();
