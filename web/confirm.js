import { html, useLayoutEffect, useRef } from './vendor/preact-htm.module.js';
import { Icon, IconButton } from './ui.js';
import { t } from './i18n.js';

export function ConfirmAction({ icon, label, text, action, cancelLabel, cancelText, armed, busy, disabled, tabIndex, className = '', end, onToggle, onConfirm }) {
  const trigger = useRef(null);
  const blocked = busy || disabled;
  useLayoutEffect(() => {
    if (armed) trigger.current.focus({ preventScroll: true });
  }, [armed]);

  function cancel(event) {
    if (busy) return;
    trigger.current.focus({ preventScroll: true });
    onToggle(event);
  }
  const triggerLabel = armed ? cancelLabel : label;
  const triggerText = armed ? cancelText : text;
  return html`<span class=${`confirm-action${end ? ' confirm-action-end' : ''}`} role=${armed ? 'group' : null}
    aria-label=${armed ? t('Confirm action') : null} onKeyDown=${armed ? (event) => {
      if (event.key === 'Escape' && !event.isComposing) {
        event.preventDefault();
        event.stopPropagation();
        cancel(event);
      }
    } : null}>
    <button type="button" class=${`${triggerText ? '' : 'icon-button '}${armed ? 'confirm-cancel' : className}`}
      ref=${trigger} aria-label=${triggerLabel} title=${triggerLabel} tabIndex=${tabIndex}
      disabled=${!armed && blocked} aria-disabled=${(armed && busy) || undefined} onClick=${armed ? cancel : onToggle}>
      <${Icon} name=${armed ? 'close' : icon} />${triggerText}
    </button>
    ${armed && html`<${IconButton} icon="check" className="confirm-accept danger" label=${action} tabIndex=${tabIndex}
      aria-disabled=${blocked || undefined} onClick=${(event) => {
        if (!blocked && event.detail < 2) onConfirm(event, trigger.current);
      }} />`}
  </span>`;
}
