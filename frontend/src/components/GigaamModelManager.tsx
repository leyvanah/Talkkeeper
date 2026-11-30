import { useCallback, useEffect, useState } from 'react';
import { useTranslations } from 'next-intl';
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { AlertCircle, CheckCircle2, Download, Loader2, Trash2, Languages } from 'lucide-react';
import { Button } from './ui/button';
import { Progress } from './ui/progress';
import { logFailure } from '@/lib/failure';
import { useDiskSpaceText } from '@/hooks/useDiskSpaceText';
import { useConfirmModelDelete } from '@/hooks/useConfirmModelDelete';
import { GIGAAM_MODELS, type GigaamModelStatus } from '@/lib/gigaam';

interface ModelEvent {
    modelName: string;
    error?: string;
}

interface DownloadProgressPayload extends ModelEvent {
    progress: {
        downloadedMb: number;
        totalMb: number;
        speedMbps: number;
        percent: number;
    };
}

interface GigaamModelManagerProps {
    version?: 'v3' | 'v4';
    isSelected: boolean;
    disabled?: boolean;
    deleteBlocked?: boolean;
    onDeleted?: () => void;
    onSelect: (modelName: string) => void | Promise<unknown>;
    /** The one model this list recommends; the card then says so instead of its own label. */
    recommended?: boolean;
}

export function GigaamModelManager({
    version = 'v3', isSelected, disabled, deleteBlocked, onDeleted, onSelect, recommended,
}: GigaamModelManagerProps) {
    const t = useTranslations('settings');
    const postCall = version === 'v4';
    const model = GIGAAM_MODELS[version];
    const diskSpaceText = useDiskSpaceText();
    const confirmDelete = useConfirmModelDelete();
    const [status, setStatus] = useState<GigaamModelStatus | null>(null);
    const [percent, setPercent] = useState(0);
    const [speed, setSpeed] = useState<number | null>(null);
    const [isDownloading, setIsDownloading] = useState(false);
    const [error, setError] = useState<string | null>(null);

    const refreshStatus = useCallback(async () => {
        try {
            const next = await invoke<GigaamModelStatus>('gigaam_get_model_status', { modelName: model.name });
            setStatus(next);
            setIsDownloading(next.downloading);
            setPercent(next.progress);
        } catch (statusError) {
            console.error('Failed to read GigaAM model status:', statusError);
            setError(t('gigaamStatusFailed'));
        }
    }, [model.name, t]);

    useEffect(() => {
        void refreshStatus();
    }, [refreshStatus]);

    useEffect(() => {
        const listeners: Promise<UnlistenFn>[] = [
            listen<DownloadProgressPayload>('gigaam-model-download-progress', (event) => {
                if (event.payload.modelName !== model.name) return;
                setIsDownloading(true);
                setPercent(event.payload.progress.percent);
                setSpeed(event.payload.progress.speedMbps);
            }),
            listen<ModelEvent>('gigaam-model-download-complete', (event) => {
                if (event.payload.modelName !== model.name) return;
                setIsDownloading(false);
                setSpeed(null);
                void refreshStatus();
            }),
            listen<ModelEvent>('gigaam-model-download-failed', (event) => {
                if (event.payload.modelName !== model.name) return;
                setIsDownloading(false);
                setSpeed(null);
                logFailure('gigaam-model-download', event.payload?.error);
                setError(diskSpaceText(event.payload?.error) ?? t('gigaamDownloadFailed'));
                void refreshStatus();
            }),
            listen<ModelEvent>('gigaam-model-download-cancelled', (event) => {
                if (event.payload.modelName !== model.name) return;
                setIsDownloading(false);
                setSpeed(null);
                void refreshStatus();
            }),
        ];

        return () => {
            listeners.forEach((pending) => {
                void pending.then((unlisten) => unlisten());
            });
        };
    }, [diskSpaceText, model.name, refreshStatus, t]);

    const startDownload = async () => {
        setError(null);
        setIsDownloading(true);
        setPercent(status?.partial ? percent : 0);
        try {
            await invoke('gigaam_download_model', { modelName: model.name });
        } catch (downloadError) {
            if (!String(downloadError).includes('Download cancelled by user')) {
                setError(diskSpaceText(downloadError) ?? t('gigaamDownloadFailed'));
            }
        } finally {
            await refreshStatus();
        }
    };

    const cancelDownload = async () => {
        try {
            await invoke('gigaam_cancel_download', { modelName: model.name });
        } catch (cancelError) {
            console.error('Failed to cancel the GigaAM download:', cancelError);
        }
    };

    const deleteModel = async () => {
        setError(null);
        try {
            await invoke('gigaam_delete_model', { modelName: model.name });
            await refreshStatus();
            onDeleted?.();
        } catch (deleteError) {
            logFailure('gigaam-model-delete', deleteError);
            setError(t('gigaamDeleteFailed'));
        }
    };

    const installed = status?.installed ?? false;
    const sizeMb = status?.sizeMb ?? model.sizeMb;
    const canDelete = !isSelected && !deleteBlocked;
    const canSelect = installed && !disabled && !isSelected && !isDownloading;

    return (
        <>
        {/* Outside the card: a click or Enter in the dialog must not select the model. */}
        {confirmDelete.dialog}
        <div
            className={`space-y-4 rounded-xl border p-4 transition-colors ${canSelect ? 'cursor-pointer hover:border-[var(--af-accent)]' : ''} ${isSelected
                ? 'border-[var(--af-accent)] bg-[var(--af-accent-soft)] ring-1 ring-blue-500/20'
                : 'border-[var(--af-border-strong)] bg-[var(--af-panel-2)]'}`}
            role={canSelect ? 'button' : undefined}
            tabIndex={canSelect ? 0 : undefined}
            aria-pressed={isSelected}
            onClick={() => {
                if (canSelect) void onSelect(model.name);
            }}
            onKeyDown={(event) => {
                if (canSelect && (event.key === 'Enter' || event.key === ' ')) {
                    event.preventDefault();
                    void onSelect(model.name);
                }
            }}
        >
            <div className="flex flex-wrap items-start justify-between gap-3">
                <div className="flex min-w-0 items-start gap-3">
                    <Languages className="mt-0.5 h-5 w-5 shrink-0 text-sky-400" />
                    <div>
                        <div className="flex flex-wrap items-center gap-2">
                            <h4 className="font-semibold">{model.title}</h4>
                            {recommended ? (
                                <span className="rounded-full bg-emerald-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-emerald-500">
                                    {t('badgeRecommendedLive')}
                                </span>
                            ) : !postCall ? (
                                <span className="rounded-full bg-sky-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-sky-400">
                                    {t('gigaamBadge')}
                                </span>
                            ) : null}
                        </div>
                        <p className="mt-1 text-sm text-[var(--af-text-2)]">
                            {t(postCall ? 'gigaamV4Description' : 'gigaamDescription')}
                        </p>
                    </div>
                </div>
                {isSelected ? (
                    <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-blue-500/40 bg-blue-500/10 px-2.5 py-1 text-xs font-medium text-blue-400">
                        <CheckCircle2 className="h-3.5 w-3.5" /> {t(postCall ? 'selectedForPostCall' : 'selectedForLive')}
                    </span>
                ) : installed ? (
                    <span className="rounded-full border border-[var(--af-border-strong)] px-2.5 py-1 text-xs font-medium text-[var(--af-text-2)]">
                        {t('clickToSelect')}
                    </span>
                ) : (
                    <span className="text-xs text-[var(--af-text-3)]">
                        {t('gigaamSizeHint', { size: sizeMb })}
                    </span>
                )}
            </div>

            <div
                className="space-y-3"
                onClick={(event) => event.stopPropagation()}
                onKeyDown={(event) => event.stopPropagation()}
            >
                {isDownloading ? (
                    <>
                        <Progress value={percent} />
                        <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-[var(--af-text-3)]">
                            <span>
                                {speed !== null
                                    ? t('gigaamDownloadingWithSpeed', {
                                        percent,
                                        speed: speed.toFixed(1),
                                    })
                                    : t('gigaamDownloading', { percent })}
                            </span>
                            <Button type="button" variant="outline" size="sm" onClick={() => void cancelDownload()}>
                                {t('gigaamCancel')}
                            </Button>
                        </div>
                    </>
                ) : installed ? (
                    <div className="flex flex-wrap items-center gap-2">
                        <span className="inline-flex items-center gap-1.5 text-xs text-emerald-500">
                            <CheckCircle2 className="h-3.5 w-3.5" />
                            {t('gigaamInstalled', { size: sizeMb })}
                        </span>
                        <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            onClick={() => confirmDelete.ask(model.title, sizeMb, deleteModel)}
                            disabled={!canDelete || disabled}
                            title={!canDelete ? t('gigaamDeleteBlocked') : undefined}
                        >
                            <Trash2 className="mr-1.5 h-3.5 w-3.5" />
                            {t('gigaamDelete')}
                        </Button>
                    </div>
                ) : (
                    <Button type="button" variant="outline" className="w-full" onClick={() => void startDownload()}>
                        {status === null ? (
                            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                        ) : (
                            <Download className="mr-2 h-4 w-4" />
                        )}
                        {status?.partial
                            ? t('gigaamResumeDownload')
                            : t('gigaamDownload', { size: sizeMb })}
                    </Button>
                )}

                {error ? (
                    <p className="inline-flex items-start gap-1.5 text-sm text-red-400">
                        <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" /> {error}
                    </p>
                ) : null}
            </div>
        </div>
        </>
    );
}
