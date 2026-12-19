import html from '../index.html?raw';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { WebHaptics } from 'web-haptics';
import { KeyboardHandler } from '../src/input/keyboard';
import { MediaControls } from '../src/ui/media-controls';
import { mediaActions } from '../src/core/protocol';

const mockRect = (el: HTMLElement, left = 100, top = 100, width = 60, height = 48) => {
    vi.spyOn(el, 'getBoundingClientRect').mockReturnValue({
        left, top, width, height,
        right: left + width, bottom: top + height,
        x: left, y: top, toJSON: () => ({}),
    });
};

const ptr = (type: string, x: number, y: number, pointerId = 1) =>
    new PointerEvent(type, { bubbles: true, cancelable: true, clientX: x, clientY: y, pointerId, button: 0, pointerType: 'touch' });

describe('button feedback: press/halo/afterglow, hold-to-repeat, and slop tolerance', () => {
    let onKeyAction: ReturnType<typeof vi.fn>;
    let hapticsTrigger: ReturnType<typeof vi.fn>;
    let mediaSend: ReturnType<typeof vi.fn>;
    let media: MediaControls;

    const get = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id)! as T;
    const qs = <T extends HTMLElement = HTMLElement>(sel: string) => document.querySelector<T>(sel)!;

    beforeEach(() => {
        vi.useFakeTimers();
        vi.spyOn(document, 'hidden', 'get').mockReturnValue(false);
        document.body.innerHTML = html;
        onKeyAction = vi.fn();
        hapticsTrigger = vi.fn();
        const haptics = { trigger: hapticsTrigger } as unknown as WebHaptics;

        new KeyboardHandler(
            get<HTMLInputElement>('keyboard-input'),
            get('btn-keyboard'),
            get('controls-area'),
            { onText: vi.fn(() => true), onKeyAction },
            haptics
        );

        mediaSend = vi.fn(() => true);
        media = new MediaControls(get('app'), mediaSend, vi.fn(), haptics);
    });

    afterEach(() => {
        media.setConnected(false);
        vi.clearAllTimers();
        vi.useRealTimers();
        vi.restoreAllMocks();
        document.body.innerHTML = '';
    });

    it('applies pressed state, outward halo, and timed afterglow on function keys', () => {
        const enter = qs<HTMLButtonElement>('#fn-panel [data-key="enter"]');
        mockRect(enter);

        enter.dispatchEvent(ptr('pointerdown', 120, 120));
        expect(enter.classList.contains('is-pressed')).toBe(true);
        expect(enter.querySelector('.btn-halo')).not.toBeNull();

        window.dispatchEvent(ptr('pointerup', 120, 120));
        expect(enter.classList.contains('is-pressed')).toBe(false);
        expect(enter.classList.contains('is-afterglow')).toBe(true);

        vi.advanceTimersByTime(140);
        expect(enter.classList.contains('is-afterglow')).toBe(false);

        vi.advanceTimersByTime(250);
        expect(enter.querySelector('.btn-halo')).toBeNull();
    });

    it('repeats directional and backspace keys while holding, keeping modifiers until release', () => {
        const shift = qs<HTMLButtonElement>('#fn-panel [data-modifier="shift"]');
        const right = qs<HTMLButtonElement>('#fn-panel [data-key="right"]');
        mockRect(right);

        shift.click();
        expect(shift.classList.contains('active')).toBe(true);

        right.dispatchEvent(ptr('pointerdown', 120, 120));
        vi.advanceTimersByTime(349);
        expect(onKeyAction).not.toHaveBeenCalled();

        vi.advanceTimersByTime(1);
        expect(onKeyAction).toHaveBeenCalledTimes(1);
        expect(onKeyAction).toHaveBeenLastCalledWith('right', 2);
        expect(shift.classList.contains('active')).toBe(true);

        vi.advanceTimersByTime(210);
        expect(onKeyAction).toHaveBeenCalledTimes(3);
        expect(hapticsTrigger).toHaveBeenCalledTimes(3);

        window.dispatchEvent(ptr('pointerup', 120, 120));
        expect(shift.classList.contains('active')).toBe(false);
        expect(right.classList.contains('is-afterglow')).toBe(true);

        // Trailing synthetic click after repeat release must be suppressed
        right.click();
        expect(onKeyAction).toHaveBeenCalledTimes(3);
    });

    it('does not repeat non-repeatable keys such as esc', () => {
        const esc = qs<HTMLButtonElement>('#fn-panel [data-key="esc"]');
        mockRect(esc);

        esc.dispatchEvent(ptr('pointerdown', 120, 120));
        vi.advanceTimersByTime(700);
        expect(onKeyAction).not.toHaveBeenCalled();

        window.dispatchEvent(ptr('pointerup', 120, 120));
        esc.click();
        expect(onKeyAction).toHaveBeenCalledExactlyOnceWith('esc', 0);
    });

    it('activates on slight edge slip (slop) and cancels when dragged far away', () => {
        const tab = qs<HTMLButtonElement>('#fn-panel [data-key="tab"]');
        mockRect(tab, 100, 100, 60, 48); // slopX = 21px, slopY = 16.8px

        // Release 15px outside right edge -> within slop -> activates once
        tab.dispatchEvent(ptr('pointerdown', 130, 124));
        window.dispatchEvent(ptr('pointermove', 175, 124));
        expect(tab.classList.contains('is-pressed')).toBe(true);
        window.dispatchEvent(ptr('pointerup', 175, 124));
        expect(onKeyAction).toHaveBeenCalledExactlyOnceWith('tab', 0);
        expect(tab.classList.contains('is-afterglow')).toBe(true);

        // Trailing click is suppressed
        tab.click();
        expect(onKeyAction).toHaveBeenCalledTimes(1);

        // Drag 50px outside right edge -> cancelled
        tab.dispatchEvent(ptr('pointerdown', 130, 124, 2));
        window.dispatchEvent(ptr('pointermove', 210, 124, 2));
        expect(tab.classList.contains('is-pressed')).toBe(false);
        window.dispatchEvent(ptr('pointerup', 210, 124, 2));
        tab.click();
        expect(onKeyAction).toHaveBeenCalledTimes(1);
    });

    it('supports hold-to-repeat on TV media volume/seek buttons without breaking pending receipts', () => {
        media.setMode('tv');
        media.setConnected(true);
        media.receive(JSON.stringify({
            type: 'media_snapshot', version: 1, revision: 1, queryId: 1,
            capabilities: Object.keys(mediaActions), unavailable: {},
            state: { volume: 50, muted: false, playing: null, fullscreen: null },
        }));

        const volUp = qs<HTMLButtonElement>('[data-media="volume_up"]');
        const mediaPanel = get('media-panel');
        mediaPanel.hidden = false;
        mockRect(volUp);

        const initialCalls = mediaSend.mock.calls.length;
        volUp.dispatchEvent(ptr('pointerdown', 120, 120));
        expect(volUp.classList.contains('is-pressed')).toBe(true);

        // First repeat fires at 350ms
        vi.advanceTimersByTime(350);
        expect(mediaSend).toHaveBeenCalledTimes(initialCalls + 1);
        const firstId = new DataView(mediaSend.mock.calls.at(-1)![0] as ArrayBuffer).getUint32(2, false);

        // While first request is still pending (disabled), next tick skips without breaking hold
        vi.advanceTimersByTime(105);
        expect(mediaSend).toHaveBeenCalledTimes(initialCalls + 1);

        // Server verifies first request -> next tick fires second volume_up
        media.receive(JSON.stringify({ type: 'media_result', version: 1, requestId: firstId, action: 'volume_up', status: 'verified' }));
        vi.advanceTimersByTime(105);
        expect(mediaSend).toHaveBeenCalledTimes(initialCalls + 2);

        window.dispatchEvent(ptr('pointerup', 120, 120));
        volUp.click();
        expect(mediaSend).toHaveBeenCalledTimes(initialCalls + 2);
    });
});
