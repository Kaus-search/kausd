// A small code editor: a textarea with a highlighted <pre> underneath it.
//
// The text is painted by the highlighter and the textarea's own glyphs are
// transparent, so the caret, selection, spellcheck-off and mobile keyboards all
// stay native. Hand-rolled on purpose — no CodeMirror, no CDN, no build step.

import { el, highlightJSON, highlightExpr } from './dom.js';

export class Editor {
  /**
   * @param {object} opts
   * @param {'json'|'expr'} opts.language
   * @param {string} opts.value
   * @param {number} opts.rows        minimum visible rows
   * @param {Function} opts.onRun     Cmd/Ctrl+Enter
   * @param {Function} opts.onChange
   */
  constructor({ language = 'json', value = '', rows = 10, onRun, onChange, oneLine = false, label } = {}) {
    this.language = language;
    this.onRun = onRun;
    this.onChange = onChange;

    this.code = el('code');
    this.pre = el('pre', { 'aria-hidden': 'true' }, [this.code]);
    this.textarea = el('textarea', {
      spellcheck: 'false',
      autocapitalize: 'off',
      autocomplete: 'off',
      autocorrect: 'off',
      rows: String(rows),
      'aria-label': label || (language === 'expr' ? 'Expression' : 'JSON'),
    });
    this.node = el('div', { class: 'editor' + (oneLine ? ' one-line' : '') }, [this.pre, this.textarea]);

    this.textarea.addEventListener('input', () => this.#sync());
    this.textarea.addEventListener('scroll', () => this.#syncScroll());
    this.textarea.addEventListener('keydown', (ev) => this.#keydown(ev));
    this.set(value);
  }

  #keydown(ev) {
    if ((ev.metaKey || ev.ctrlKey) && ev.key === 'Enter') {
      ev.preventDefault();
      if (this.onRun) this.onRun(this.get());
      return;
    }
    if (ev.key === 'Tab' && !ev.shiftKey) {
      ev.preventDefault();
      const { selectionStart: a, selectionEnd: b, value } = this.textarea;
      this.textarea.value = value.slice(0, a) + '  ' + value.slice(b);
      this.textarea.selectionStart = this.textarea.selectionEnd = a + 2;
      this.#sync();
    }
  }

  #sync() {
    const src = this.textarea.value;
    this.code.innerHTML = this.language === 'expr' ? highlightExpr(src) : highlightJSON(src);
    this.#syncScroll();
    if (this.onChange) this.onChange(src);
  }

  #syncScroll() {
    this.pre.scrollTop = this.textarea.scrollTop;
    this.pre.scrollLeft = this.textarea.scrollLeft;
  }

  get() { return this.textarea.value; }

  set(value) {
    this.textarea.value = value;
    this.#sync();
  }

  /** Insert at the caret, which is how the snippet buttons work. */
  insert(text) {
    const { selectionStart: a, selectionEnd: b, value } = this.textarea;
    this.textarea.value = value.slice(0, a) + text + value.slice(b);
    const caret = a + text.length;
    this.textarea.selectionStart = this.textarea.selectionEnd = caret;
    this.textarea.focus();
    this.#sync();
  }

  focus() { this.textarea.focus(); }

  /** Parse as JSON, throwing a message that points at the offending text. */
  json() {
    const src = this.get().trim();
    if (!src) throw new SyntaxError('the editor is empty');
    try {
      return JSON.parse(src);
    } catch (err) {
      throw new SyntaxError(`invalid JSON: ${err.message}`);
    }
  }

  /** Reformat, keeping the caret roughly where it was. */
  format() {
    try {
      this.set(JSON.stringify(this.json(), null, 2));
      return null;
    } catch (err) {
      return err;
    }
  }
}

/** The footer every editor gets: the keyboard hint plus any extra controls. */
export function editorFoot(extra = []) {
  const mac = navigator.platform ? /Mac|iPhone|iPad/.test(navigator.platform) : false;
  const hint = el('span', { class: 'row tight' }, [
    el('kbd', { text: mac ? '⌘' : 'Ctrl' }),
    el('kbd', { text: '↵' }),
    el('span', { text: 'run' }),
  ]);
  return el('div', { class: 'editor-foot' }, [hint, ...extra]);
}
