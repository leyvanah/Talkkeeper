'use client';

import { useEffect, useId, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useTranslations } from 'next-intl';
import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { logFailure, toastFailure } from '@/lib/failure';

interface ReminderPrompt {
  id: string;
  remainingMs: number;
}

interface Reminder {
  id: string;
  expiresAt: number;
}

export function LongRecordingReminder() {
  const [reminder, setReminder] = useState<Reminder | null>(null);

  useEffect(() => {
    let disposed = false;
    let heardChange = false;
    let unlisten: (() => void) | undefined;

    const show = (prompt: ReminderPrompt | null) => {
      setReminder(prompt ? { id: prompt.id, expiresAt: performance.now() + prompt.remainingMs } : null);
    };

    void listen<ReminderPrompt | null>('recording-reminder-changed', ({ payload }) => {
      if (disposed) return;
      heardChange = true;
      show(payload);
    }).then(async (unsubscribe) => {
      if (disposed) {
        unsubscribe();
        return;
      }
      unlisten = unsubscribe;
      const pending = await invoke<ReminderPrompt | null>('pending_recording_reminder');
      if (!disposed && !heardChange) show(pending);
    }).catch((error) => {
      if (!disposed) logFailure('recording-reminder-listen', error);
    });

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  if (!reminder) return null;

  return (
    <ReminderDialog
      key={reminder.id}
      reminder={reminder}
      onAnswered={() => setReminder((current) => current?.id === reminder.id ? null : current)}
    />
  );
}

function secondsLeft(expiresAt: number) {
  return Math.max(0, Math.ceil((expiresAt - performance.now()) / 1000));
}

function ReminderDialog({ reminder, onAnswered }: { reminder: Reminder; onAnswered: () => void }) {
  const t = useTranslations('app');
  const descriptionId = useId();
  const timerId = useId();
  const [seconds, setSeconds] = useState(() => secondsLeft(reminder.expiresAt));
  const [suppress, setSuppress] = useState(false);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    const update = () => setSeconds(secondsLeft(reminder.expiresAt));
    update();
    const timer = window.setInterval(update, 200);
    return () => window.clearInterval(timer);
  }, [reminder.expiresAt]);

  const answer = async (keepRecording: boolean) => {
    setSubmitting(true);
    try {
      await invoke('answer_recording_reminder', { id: reminder.id, keepRecording, suppress });
      onAnswered();
    } catch (error) {
      toastFailure(t('longRecordingReminderFailed'), 'recording-reminder-answer', error);
      setSubmitting(false);
    }
  };

  const disabled = submitting || seconds === 0;

  return (
    <Dialog open>
      <DialogContent
        className="sm:max-w-md"
        aria-describedby={`${descriptionId} ${timerId}`}
        showCloseButton={false}
        onEscapeKeyDown={(event) => event.preventDefault()}
        onInteractOutside={(event) => event.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle>{t('longRecordingReminderTitle')}</DialogTitle>
          <DialogDescription id={descriptionId}>{t('longRecordingReminderQuestion')}</DialogDescription>
        </DialogHeader>
        <p id={timerId} role="timer" className="text-sm font-medium tabular-nums">
          {seconds > 0 ? t('longRecordingReminderCountdown', { seconds }) : t('longRecordingReminderStopping')}
        </p>
        <label className="flex items-center gap-2 text-sm">
          <input
            type="checkbox"
            checked={suppress}
            disabled={disabled}
            onChange={(event) => setSuppress(event.target.checked)}
            className="h-4 w-4 accent-[var(--af-accent)]"
          />
          {t('longRecordingReminderSuppress')}
        </label>
        <DialogFooter>
          <Button variant="outline" disabled={disabled} onClick={() => void answer(false)}>
            {t('longRecordingReminderNo')}
          </Button>
          <Button disabled={disabled} onClick={() => void answer(true)}>
            {t('longRecordingReminderYes')}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
