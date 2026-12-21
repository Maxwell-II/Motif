import { useState, useEffect, useRef, useCallback } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { LogicalSize } from '@tauri-apps/api/dpi';
import { emit } from '@tauri-apps/api/event';
import { invoke } from '@tauri-apps/api/core';
import { createItem } from '../db/repo';
import { parseCapture } from '../lib/parseCapture';
import { applyTheme, useSettingsStore, type Theme } from '../stores/settingsStore';
import { STRINGS } from '../lib/strings';
import { isImeComposing } from '../lib/ime';
import { spliceVoiceText, useVoiceInput } from '../hooks/useVoiceInput';

const WIN_W = 560;
const PADDING_V = 24;
const NOTICE_H = 20;
const MIN_WIN_H = 48;
const MAX_TEXTAREA_H = 280;

function MicIcon({ active }: { active: boolean }) {
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      width="15"
      height="15"
      viewBox="0 0 24 24"
      fill={active ? 'currentColor' : 'none'}
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="9" y="2" width="6" height="12" rx="3" />
      <path d="M5 10a7 7 0 0 0 14 0" />
      <line x1="12" y1="19" x2="12" y2="22" />
    </svg>
  );
}

export default function CaptureWindow() {
  const [text, setText] = useState('');
  const [flash, setFlash] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const win = getCurrentWindow();
  const lang = useSettingsStore((s) => s.lang);
  const s = STRINGS[lang];

  const adjustSizeWithExtra = useCallback(
    async (extraH: number) => {
      const el = textareaRef.current;
      if (!el) return;
      el.style.height = 'auto';
      const clamped = Math.min(el.scrollHeight, MAX_TEXTAREA_H);
      el.style.height = clamped + 'px';
      await win.setSize(new LogicalSize(WIN_W, Math.max(MIN_WIN_H, clamped + PADDING_V + extraH)));
    },
    [win],
  );

  const handleVoiceResult = useCallback(
    (spoken: string) => {
      const el = textareaRef.current;
      setText((prev) => {
        const start = el ? el.selectionStart : prev.length;
        const end = el ? el.selectionEnd : prev.length;
        const { next, caret } = spliceVoiceText(prev, spoken, start, end);
        requestAnimationFrame(() => {
          const target = textareaRef.current;
          if (target) {
            target.focus();
            target.setSelectionRange(caret, caret);
          }
          adjustSizeWithExtra(0);
        });
        return next;
      });
    },
    [adjustSizeWithExtra],
  );

  const voice = useVoiceInput({
    onResult: handleVoiceResult,
    notReadyMessage: s.voice_not_ready,
  });

  const voiceNotice =
    voice.status === 'recording'
      ? s.voice_recording_hint
      : voice.status === 'transcribing'
        ? s.voice_transcribing
        : voice.error;

  const extraH = voiceNotice ? NOTICE_H : 0;

  const resetSize = useCallback(async () => {
    if (textareaRef.current) textareaRef.current.style.height = 'auto';
    await win.setSize(new LogicalSize(WIN_W, MIN_WIN_H));
  }, [win]);

  const adjustSize = useCallback(
    () => adjustSizeWithExtra(extraH),
    [adjustSizeWithExtra, extraH],
  );

  useEffect(() => {
    adjustSize();
  }, [extraH, adjustSize]);

  useEffect(() => {
    const handleFocus = () => {
      // Re-apply theme in case main window changed it
      const savedTheme = (localStorage.getItem('motif-theme') as Theme | null) ?? 'system';
      applyTheme(savedTheme);

      // 失焦隐藏时保留草稿:有草稿则按内容恢复高度,光标置于末尾;无草稿则收回单行
      const hasDraft = !!textareaRef.current?.value;
      if (hasDraft || extraH > 0) adjustSize();
      else resetSize();
      setTimeout(() => {
        const el = textareaRef.current;
        if (!el) return;
        el.focus();
        const end = el.value.length;
        el.setSelectionRange(end, end);
      }, 50);
    };
    window.addEventListener('focus', handleFocus);
    return () => window.removeEventListener('focus', handleFocus);
  }, [resetSize, adjustSize, extraH]);

  // 只有保存成功或 Esc 才清空草稿后隐藏(失焦隐藏由 Rust 端处理,不经过这里)
  const doHide = useCallback(async () => {
    setText('');
    await resetSize();
    await invoke('hide_capture');
  }, [resetSize]);

  const handleKeyDown = async (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    // 窗内快捷键 Alt+V 切换语音录音（不干扰正常输入）
    if (e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey && e.code === 'KeyV') {
      e.preventDefault();
      voice.toggle();
      return;
    }

    // 输入法组字中(含回车上屏)的按键一律交给输入法
    if (isImeComposing(e)) return;

    if (e.key === 'Escape') {
      e.preventDefault();
      // 录音中按 Esc 仅取消本次录音，保留已有草稿、不隐藏窗口
      if (voice.status === 'recording') {
        await voice.cancel();
        return;
      }
      if (voice.status === 'transcribing') return;
      await doHide();
      return;
    }

    // Enter / Shift+Enter 走 textarea 默认换行;Cmd/Ctrl+Enter 保存
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) {
      e.preventDefault();
      if (voice.status === 'recording' || voice.status === 'transcribing') return;
      // `w ` 前缀 → 单词;前缀后为空等同空输入
      const { content, kind } = parseCapture(text);
      if (!content) {
        await doHide();
        return;
      }

      try {
        await createItem(content, kind);
        await emit('item-created', null);
      } catch (err) {
        console.error('保存失败', err);
        return;
      }

      setFlash(true);
      setTimeout(async () => {
        setFlash(false);
        await doHide();
      }, 100);
    }
  };

  const micTitle =
    voice.status === 'recording'
      ? s.voice_stop_title
      : voice.status === 'transcribing'
        ? s.voice_transcribing
        : s.voice_start_title;

  return (
    <div
      className={`w-full h-full flex flex-col px-3 py-3 border transition-colors duration-75 ${
        flash
          ? 'bg-emerald-50 dark:bg-emerald-950 border-emerald-300 dark:border-emerald-700'
          : voice.status === 'recording'
            ? 'bg-canvas border-danger/60'
            : 'bg-canvas border-line'
      }`}
    >
      <div className="w-full flex items-start gap-2">
        <textarea
          ref={textareaRef}
          value={text}
          onChange={(e) => {
            setText(e.target.value);
            adjustSize();
          }}
          onKeyDown={handleKeyDown}
          placeholder={s.capture_placeholder}
          rows={1}
          className="flex-1 resize-none border-0 outline-none bg-transparent text-sm text-fg placeholder:text-fg-ghost leading-relaxed"
          style={{ minHeight: '24px', overflowY: 'auto' }}
        />
        <button
          type="button"
          tabIndex={-1}
          onMouseDown={(e) => e.preventDefault()}
          onClick={voice.toggle}
          disabled={voice.status === 'transcribing'}
          title={micTitle}
          aria-label={micTitle}
          className={`w-6 h-6 shrink-0 flex items-center justify-center rounded transition-colors ${
            voice.status === 'recording'
              ? 'text-danger bg-danger/10 animate-pulse'
              : voice.status === 'transcribing'
                ? 'text-fg-faint animate-pulse cursor-wait'
                : 'text-fg-faint hover:text-fg-2 hover:bg-wash'
          }`}
        >
          <MicIcon active={voice.status === 'recording'} />
        </button>
      </div>
      {voiceNotice && (
        <p
          className={`text-[11px] leading-tight mt-1 truncate ${
            voice.status === 'recording'
              ? 'text-danger'
              : voice.error
                ? 'text-warn'
                : 'text-fg-faint'
          }`}
        >
          {voiceNotice}
        </p>
      )}
    </div>
  );
}
