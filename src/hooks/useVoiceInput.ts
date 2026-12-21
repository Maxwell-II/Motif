import { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';

export type VoiceInputStatus = 'idle' | 'recording' | 'transcribing' | 'error';

export interface UseVoiceInputOptions {
  onResult: (text: string) => void;
  notReadyMessage: string;
}

export function useVoiceInput({ onResult, notReadyMessage }: UseVoiceInputOptions) {
  const [status, setStatus] = useState<VoiceInputStatus>('idle');
  const [error, setError] = useState<string | null>(null);
  const statusRef = useRef<VoiceInputStatus>('idle');
  const onResultRef = useRef(onResult);
  const notReadyRef = useRef(notReadyMessage);
  const errTimerRef = useRef<number | null>(null);

  onResultRef.current = onResult;
  notReadyRef.current = notReadyMessage;

  const setState = useCallback((next: VoiceInputStatus) => {
    statusRef.current = next;
    setStatus(next);
  }, []);

  const clearErrTimer = useCallback(() => {
    if (errTimerRef.current !== null) {
      window.clearTimeout(errTimerRef.current);
      errTimerRef.current = null;
    }
  }, []);

  const showError = useCallback(
    (raw: unknown) => {
      const msg = typeof raw === 'string' ? raw : raw instanceof Error ? raw.message : String(raw);
      const display = msg.includes('VOICE_NOT_READY') ? notReadyRef.current : msg;
      setError(display);
      setState('error');
      clearErrTimer();
      errTimerRef.current = window.setTimeout(() => {
        setError(null);
        if (statusRef.current === 'error') setState('idle');
      }, 4500);
    },
    [clearErrTimer, setState],
  );

  const toggle = useCallback(async () => {
    const cur = statusRef.current;
    if (cur === 'transcribing') return;

    if (cur === 'idle' || cur === 'error') {
      clearErrTimer();
      setError(null);
      try {
        await invoke('voice_start_recording');
        setState('recording');
      } catch (e) {
        showError(e);
      }
      return;
    }

    if (cur === 'recording') {
      setState('transcribing');
      try {
        const text = await invoke<string>('voice_stop_and_transcribe');
        setState('idle');
        const trimmed = text.trim();
        if (trimmed) onResultRef.current(trimmed);
      } catch (e) {
        showError(e);
      }
    }
  }, [clearErrTimer, setState, showError]);

  const cancel = useCallback(async () => {
    if (statusRef.current !== 'recording') return;
    clearErrTimer();
    setError(null);
    setState('idle');
    try {
      await invoke('voice_cancel_recording');
    } catch {
      // 忽略取消时的竞态错误
    }
  }, [clearErrTimer, setState]);

  useEffect(() => {
    return () => {
      clearErrTimer();
      if (statusRef.current === 'recording') {
        invoke('voice_cancel_recording').catch(() => {});
      }
    };
  }, [clearErrTimer]);

  return { status, error, toggle, cancel };
}

/** 极简文本拼接：仅在相邻均为 ASCII 字母/数字时补一个空格 */
export function spliceVoiceText(
  current: string,
  inserted: string,
  selStart: number,
  selEnd: number,
): { next: string; caret: number } {
  const before = current.slice(0, selStart);
  const after = current.slice(selEnd);
  const needSpaceBefore = /[A-Za-z0-9]$/.test(before) && /^[A-Za-z0-9]/.test(inserted);
  const needSpaceAfter = /[A-Za-z0-9]$/.test(inserted) && /^[A-Za-z0-9]/.test(after);
  const mid = `${needSpaceBefore ? ' ' : ''}${inserted}${needSpaceAfter ? ' ' : ''}`;
  return {
    next: before + mid + after,
    caret: before.length + mid.length,
  };
}
