import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslations } from 'next-intl';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { AlertCircle, BookOpen, Check, CheckCircle2, ChevronDown, Clock3, Languages, Loader2, Radio, Zap } from 'lucide-react';
import { Textarea } from './ui/textarea';
import { Button } from './ui/button';
import { Label } from './ui/label';
import { ModelManager } from './WhisperModelManager';
import { ParakeetModelManager } from './ParakeetModelManager';
import { ExternalSttSettings } from './ExternalSttSettings';
import { GigaamModelManager } from './GigaamModelManager';
import type { RawModelInfo } from '@/hooks/useTranscriptionModels';
import { isVisibleParakeetModel } from '@/lib/parakeet';
import { logFailure, toastFailure } from '@/lib/failure';
import { GIGAAM_MODEL_NAME, GIGAAM_V4_MODEL_NAME, getInstalledGigaamModels } from '@/lib/gigaam';
import { recommendedLiveModel, recommendedPostCallModel } from '@/lib/recording-options';
import { useAppLocale } from '@/contexts/LocaleContext';

export interface TranscriptModelProps {
    provider: 'localWhisper' | 'parakeet' | 'gigaam' | 'externalStt' | 'deepgram' | 'elevenLabs' | 'groq' | 'openai';
    model: string;
    apiKey?: string | null;
}

export interface TranscriptSettingsProps {
    transcriptModelConfig: TranscriptModelProps;
    setTranscriptModelConfig: (config: TranscriptModelProps) => void;
    onModelSelect?: () => void;
}

interface WhisperVocabularyConfig {
    global: string;
    meeting: string;
}

interface PostCallTranscriptConfig {
    provider: 'live' | 'whisper' | 'parakeet' | 'gigaam';
    model: string;
}

interface InstalledModel {
    provider: 'whisper' | 'parakeet' | 'gigaam';
    name: string;
}

const DEFAULT_POST_CALL_CONFIG: PostCallTranscriptConfig = {
    provider: 'live',
    model: '',
};

export function TranscriptSettings({ transcriptModelConfig, setTranscriptModelConfig, onModelSelect }: TranscriptSettingsProps) {
    const t = useTranslations('settings');
    const { locale } = useAppLocale();
    // One recommendation per list, by the interface language.
    const recommendedLive = recommendedLiveModel(locale);
    const recommendedPostCall = recommendedPostCallModel(locale);
    const [uiProvider, setUiProvider] = useState<TranscriptModelProps['provider']>(transcriptModelConfig.provider);
    const [whisperManagerOpen, setWhisperManagerOpen] = useState(false);
    const [installedModels, setInstalledModels] = useState<InstalledModel[]>([]);
    const [installedModelsLoaded, setInstalledModelsLoaded] = useState(false);
    const [isSavingLive, setIsSavingLive] = useState(false);
    const [postCallConfig, setPostCallConfig] = useState<PostCallTranscriptConfig>(DEFAULT_POST_CALL_CONFIG);
    const [isLoadingPostCall, setIsLoadingPostCall] = useState(true);
    const [isSavingPostCall, setIsSavingPostCall] = useState(false);
    const [postCallSaved, setPostCallSaved] = useState(false);
    const [postCallError, setPostCallError] = useState<string | null>(null);
    const [vocabulary, setVocabulary] = useState('');
    const [isSavingVocabulary, setIsSavingVocabulary] = useState(false);
    const [vocabularySaved, setVocabularySaved] = useState(false);
    const [vocabularyError, setVocabularyError] = useState<string | null>(null);
    const vocabularyRevisionRef = useRef(0);
    const liveSaveInFlightRef = useRef(false);
    const postCallSaveInFlightRef = useRef(false);
    const postCallRevisionRef = useRef(0);
    const postCallSectionRef = useRef<HTMLDivElement>(null);

    const refreshInstalledModels = useCallback(async () => {
        const [whisperModels, parakeetModels, gigaam] = await Promise.all([
            invoke<RawModelInfo[]>('whisper_get_available_models').catch(() => []),
            invoke<RawModelInfo[]>('parakeet_get_available_models').catch(() => []),
            getInstalledGigaamModels(),
        ]);
        setInstalledModels([
            ...parakeetModels
                .filter((model) => model.status === 'Available' && isVisibleParakeetModel(model.name))
                .map((model) => ({ provider: 'parakeet' as const, name: model.name })),
            ...whisperModels
                .filter((model) => model.status === 'Available')
                .map((model) => ({ provider: 'whisper' as const, name: model.name })),
            ...gigaam.map(({ name }) => ({ provider: 'gigaam' as const, name })),
        ]);
        setInstalledModelsLoaded(true);
    }, []);

    useEffect(() => {
        const pending = listen('gigaam-model-download-complete', () => void refreshInstalledModels());
        return () => {
            void pending.then((unlisten) => unlisten());
        };
    }, [refreshInstalledModels]);

    useEffect(() => {
        setUiProvider(transcriptModelConfig.provider);
    }, [transcriptModelConfig.provider]);

    useEffect(() => {
        const requestedSection = sessionStorage.getItem('meetily-settings-transcription-section');
        sessionStorage.removeItem('meetily-settings-transcription-section');
        sessionStorage.removeItem('meetily-settings-transcription-provider');
        if (requestedSection === 'post-call') {
            setWhisperManagerOpen(true);
            window.setTimeout(() => postCallSectionRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' }), 100);
        }
    }, []);

    useEffect(() => {
        void refreshInstalledModels();
        invoke<PostCallTranscriptConfig>('api_get_post_call_transcript_config')
            .then((config) => setPostCallConfig(config || DEFAULT_POST_CALL_CONFIG))
            .catch((error) => {
                console.error('Failed to load post-call transcription config:', error);
                setPostCallError(t('postCallLoadFailed'));
            })
            .finally(() => setIsLoadingPostCall(false));
    }, [refreshInstalledModels]);

    useEffect(() => {
        const revision = vocabularyRevisionRef.current;
        invoke<WhisperVocabularyConfig>('api_get_whisper_vocabulary', { meetingId: null })
            .then((config) => {
                if (vocabularyRevisionRef.current === revision) {
                    setVocabulary(config.global || '');
                }
            })
            .catch((error) => {
                console.error('Failed to load Whisper vocabulary:', error);
                setVocabularyError(t('vocabularyLoadFailed'));
            });
    }, []);

    const saveLiveConfig = async (provider: 'localWhisper' | 'parakeet' | 'gigaam' | 'externalStt', model: string): Promise<boolean> => {
        if (liveSaveInFlightRef.current) return false;
        liveSaveInFlightRef.current = true;
        setIsSavingLive(true);
        const nextConfig: TranscriptModelProps = {
            ...transcriptModelConfig,
            provider,
            model,
            apiKey: null,
        };
        try {
            await invoke('api_save_transcript_config', {
                provider,
                model,
                apiKey: null,
            });
            setUiProvider(provider);
            setTranscriptModelConfig(nextConfig);
            onModelSelect?.();
            return true;
        } catch (error) {
            toastFailure(t('liveModelSaveFailed'), 'live-model-save', error);
            return false;
        } finally {
            liveSaveInFlightRef.current = false;
            setIsSavingLive(false);
        }
    };

    const savePostCallConfig = async (nextConfig: PostCallTranscriptConfig): Promise<boolean> => {
        if (postCallSaveInFlightRef.current) return false;
        postCallSaveInFlightRef.current = true;
        const previousConfig = postCallConfig;
        const revision = ++postCallRevisionRef.current;
        setPostCallConfig(nextConfig);
        setIsSavingPostCall(true);
        setPostCallSaved(false);
        setPostCallError(null);
        try {
            await invoke('api_save_post_call_transcript_config', {
                provider: nextConfig.provider,
                model: nextConfig.model,
            });
            if (postCallRevisionRef.current === revision) {
                setPostCallSaved(true);
                window.setTimeout(() => setPostCallSaved(false), 2000);
            }
            return true;
        } catch (error) {
            if (postCallRevisionRef.current === revision) {
                setPostCallConfig(previousConfig);
                logFailure('post-call-model-save', error);
                setPostCallError(t('postCallSaveFailed'));
            }
            return false;
        } finally {
            postCallSaveInFlightRef.current = false;
            if (postCallRevisionRef.current === revision) {
                setIsSavingPostCall(false);
            }
        }
    };

    const handlePostCallWhisperSelect = async (modelName: string) => {
        void refreshInstalledModels();
        if (!modelName) {
            if (postCallConfig.provider === 'whisper') {
                const saved = await savePostCallConfig(DEFAULT_POST_CALL_CONFIG);
                if (!saved) return false;
            }
            if (uiProvider === 'localWhisper') {
                const parakeetFallback = installedModels.find((model) => model.provider === 'parakeet');
                if (parakeetFallback) {
                    await saveLiveConfig('parakeet', parakeetFallback.name);
                }
            }
            return true;
        }
        const saved = await savePostCallConfig({ provider: 'whisper', model: modelName });
        if (!saved) return false;
        return true;
    };

    const handleParakeetModelSelect = async (modelName: string) => {
        if (!modelName) return;
        const saved = await saveLiveConfig('parakeet', modelName);
        void refreshInstalledModels();
        return saved;
    };

    const saveVocabulary = async () => {
        setIsSavingVocabulary(true);
        setVocabularySaved(false);
        setVocabularyError(null);
        const revision = vocabularyRevisionRef.current;
        try {
            const normalized = await invoke<string>('api_save_global_whisper_vocabulary', { vocabulary });
            if (vocabularyRevisionRef.current === revision) {
                setVocabulary(normalized);
            }
            setVocabularySaved(true);
            window.setTimeout(() => setVocabularySaved(false), 2000);
        } catch (error) {
            logFailure('vocabulary-save', error);
            setVocabularyError(t('vocabularySaveFailed'));
        } finally {
            setIsSavingVocabulary(false);
        }
    };

    const installedWhisperModels = installedModels.filter((model) => model.provider === 'whisper');
    const installedParakeetModel = installedModels.find((model) => model.provider === 'parakeet');
    const installedGigaamModel = installedModels.find((model) => model.name === GIGAAM_MODEL_NAME);
    const liveWhisperModel = installedWhisperModels.find((model) => model.name === transcriptModelConfig.model)
        || (postCallConfig.provider === 'whisper'
            ? installedWhisperModels.find((model) => model.name === postCallConfig.model)
            : undefined)
        || installedWhisperModels[0];
    const effectivePostCallProvider = postCallConfig.provider === 'live'
        // "Same as live" can also point at the external service, which has no card here
        ? (uiProvider === 'localWhisper' ? 'whisper' : uiProvider === 'parakeet' ? 'parakeet' : uiProvider)
        : postCallConfig.provider;
    const effectivePostCallModel = postCallConfig.provider === 'live'
        ? transcriptModelConfig.model
        : postCallConfig.model;
    const postCallWhisperModel = installedWhisperModels.find((model) => model.name === effectivePostCallModel)
        || installedWhisperModels[0];
    const postCallGigaamName = effectivePostCallModel || GIGAAM_MODEL_NAME;
    const gigaamV4Selected = effectivePostCallProvider === 'gigaam' && postCallGigaamName === GIGAAM_V4_MODEL_NAME;
    const gigaamV3Selected = effectivePostCallProvider === 'gigaam' && postCallGigaamName === GIGAAM_MODEL_NAME;
    // Chosen for post-call but not on disk: the enhancement falls back to another model.
    const postCallModelMissing = !isLoadingPostCall && installedModelsLoaded && (
        (effectivePostCallProvider === 'whisper' && !postCallWhisperModel)
        || (effectivePostCallProvider === 'parakeet' && !installedParakeetModel)
        || (effectivePostCallProvider === 'gigaam' && !installedModels.some((model) => model.name === postCallGigaamName)));
    const whisperIsActive = uiProvider === 'localWhisper' || postCallConfig.provider === 'whisper';
    const openWhisperManager = () => {
        setWhisperManagerOpen(true);
        window.setTimeout(() => postCallSectionRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' }), 50);
    };

    return (
        <div className="space-y-6 pb-6">
            <section className="space-y-4 rounded-xl border border-[var(--af-border)] bg-[var(--af-panel-2)] p-4 text-[var(--af-text)] sm:p-5">
                <div className="flex items-start gap-3">
                    <Radio className="mt-0.5 h-5 w-5 shrink-0 text-blue-500" />
                    <div className="min-w-0 flex-1">
                        <h3 className="font-semibold">{t('liveTranscriptionTitle')}</h3>
                        <p className="mt-1 text-sm text-muted-foreground">
                            {t('liveTranscriptionDescription')}
                        </p>
                    </div>
                </div>

                <div
                    className={`space-y-4 rounded-xl border p-4 transition-colors ${installedParakeetModel && !isSavingLive ? 'cursor-pointer hover:border-[var(--af-accent)]' : ''} ${uiProvider === 'parakeet'
                    ? 'border-[var(--af-accent)] bg-[var(--af-accent-soft)] ring-1 ring-blue-500/20'
                    : 'border-[var(--af-border-strong)] bg-[var(--af-panel-2)]'}`}
                    role={installedParakeetModel ? 'button' : undefined}
                    tabIndex={installedParakeetModel ? 0 : undefined}
                    aria-pressed={uiProvider === 'parakeet'}
                    onClick={() => {
                        if (installedParakeetModel && !isSavingLive) {
                            void saveLiveConfig('parakeet', installedParakeetModel.name);
                        }
                    }}
                    onKeyDown={(event) => {
                        if (installedParakeetModel && !isSavingLive && (event.key === 'Enter' || event.key === ' ')) {
                            event.preventDefault();
                            void saveLiveConfig('parakeet', installedParakeetModel.name);
                        }
                    }}
                >
                    <div className="flex flex-wrap items-start justify-between gap-3">
                        <div className="flex min-w-0 items-start gap-3">
                            <Zap className="mt-0.5 h-5 w-5 shrink-0 text-amber-400" />
                            <div>
                                <div className="flex flex-wrap items-center gap-2">
                                    <h4 className="font-semibold">Parakeet</h4>
                                    {recommendedLive === 'parakeet' ? (
                                        <span className="rounded-full bg-emerald-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-emerald-500">
                                            {t('badgeRecommendedLive')}
                                        </span>
                                    ) : null}
                                </div>
                                <p className="mt-1 text-sm text-[var(--af-text-2)]">
                                    {t('parakeetLiveDescription')}
                                </p>
                            </div>
                        </div>
                        {uiProvider === 'parakeet' ? (
                            <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-blue-500/40 bg-blue-500/10 px-2.5 py-1 text-xs font-medium text-blue-400">
                                <CheckCircle2 className="h-3.5 w-3.5" /> {t('selectedForLive')}
                            </span>
                        ) : installedParakeetModel ? (
                            <span className="rounded-full border border-[var(--af-border-strong)] px-2.5 py-1 text-xs font-medium text-[var(--af-text-2)]">
                                {t('clickToSelect')}
                            </span>
                        ) : (
                            <span className="text-xs text-[var(--af-text-3)]">{t('downloadBelow')}</span>
                        )}
                    </div>
                    <div className={isSavingLive ? 'pointer-events-none opacity-70' : ''} onClick={(event) => event.stopPropagation()} onKeyDown={(event) => event.stopPropagation()}>
                        <ParakeetModelManager
                            selectedModel={uiProvider === 'parakeet' ? transcriptModelConfig.model : undefined}
                            onModelSelect={handleParakeetModelSelect}
                            autoSave={false}
                        />
                    </div>
                </div>

                <div
                    className={`space-y-4 rounded-xl border p-4 transition-colors ${liveWhisperModel && !isSavingLive ? 'cursor-pointer hover:border-[var(--af-accent)]' : ''} ${uiProvider === 'localWhisper'
                    ? 'border-[var(--af-accent)] bg-[var(--af-accent-soft)] ring-1 ring-blue-500/20'
                    : 'border-[var(--af-border-strong)] bg-[var(--af-panel-2)]'}`}
                    role={liveWhisperModel ? 'button' : undefined}
                    tabIndex={liveWhisperModel ? 0 : undefined}
                    aria-pressed={uiProvider === 'localWhisper'}
                    onClick={() => {
                        if (liveWhisperModel && !isSavingLive) {
                            void saveLiveConfig('localWhisper', liveWhisperModel.name);
                        }
                    }}
                    onKeyDown={(event) => {
                        if (liveWhisperModel && !isSavingLive && (event.key === 'Enter' || event.key === ' ')) {
                            event.preventDefault();
                            void saveLiveConfig('localWhisper', liveWhisperModel.name);
                        }
                    }}
                >
                    <div className="flex flex-wrap items-start justify-between gap-3">
                        <div className="flex min-w-0 items-start gap-3">
                            <Languages className="mt-0.5 h-5 w-5 shrink-0 text-violet-400" />
                            <div>
                                <div className="flex flex-wrap items-center gap-2">
                                    <h4 className="font-semibold">Whisper</h4>
                                </div>
                                <p className="mt-1 text-sm text-[var(--af-text-2)]">
                                    {t('whisperLiveDescription')}
                                </p>
                            </div>
                        </div>
                        {uiProvider === 'localWhisper' ? (
                            <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-blue-500/40 bg-blue-500/10 px-2.5 py-1 text-xs font-medium text-blue-400">
                                <CheckCircle2 className="h-3.5 w-3.5" /> {t('selectedForLive')}
                            </span>
                        ) : liveWhisperModel ? (
                            <span className="rounded-full border border-[var(--af-border-strong)] px-2.5 py-1 text-xs font-medium text-[var(--af-text-2)]">
                                {t('clickToSelect')}
                            </span>
                        ) : null}
                    </div>
                    {liveWhisperModel ? (
                        <p className="text-xs text-[var(--af-text-3)]">
                            {t('usesWhisperModel', { model: liveWhisperModel.name })}
                        </p>
                    ) : (
                        <Button type="button" variant="outline" className="w-full" onClick={(event) => {
                            event.stopPropagation();
                            openWhisperManager();
                        }}>
                            {t('installWhisperForUse')}
                        </Button>
                    )}
                </div>

                <GigaamModelManager
                    isSelected={uiProvider === 'gigaam'}
                    deleteBlocked={gigaamV3Selected}
                    onDeleted={() => void refreshInstalledModels()}
                    disabled={isSavingLive}
                    onSelect={(modelName) => saveLiveConfig('gigaam', modelName)}
                    recommended={recommendedLive === 'gigaam'}
                />

                <ExternalSttSettings
                    isSelected={uiProvider === 'externalStt'}
                    disabled={isSavingLive}
                    onSelect={(modelLabel) => saveLiveConfig('externalStt', modelLabel)}
                />
            </section>

            <section ref={postCallSectionRef} className="scroll-mt-6 space-y-4 rounded-xl border border-[var(--af-border)] bg-[var(--af-panel-2)] p-4 text-[var(--af-text)] sm:p-5">
                <div className="flex items-start gap-3">
                    <Clock3 className="mt-0.5 h-5 w-5 shrink-0 text-violet-500" />
                    <div className="min-w-0 flex-1">
                        <h3 className="font-semibold">{t('postCallTitle')}</h3>
                        <p className="mt-1 text-sm text-muted-foreground">
                            {t('postCallDescription')}
                        </p>
                    </div>
                </div>

                <div
                    className={`space-y-3 rounded-xl border p-4 transition-colors ${postCallWhisperModel && !isLoadingPostCall && !isSavingPostCall ? 'cursor-pointer hover:border-[var(--af-accent)]' : ''} ${effectivePostCallProvider === 'whisper'
                    ? 'border-[var(--af-accent)] bg-[var(--af-accent-soft)] ring-1 ring-blue-500/20'
                    : 'border-[var(--af-border-strong)] bg-[var(--af-panel-2)]'}`}
                    role={postCallWhisperModel ? 'button' : undefined}
                    tabIndex={postCallWhisperModel ? 0 : undefined}
                    aria-pressed={effectivePostCallProvider === 'whisper'}
                    onClick={() => {
                        if (postCallWhisperModel && !isLoadingPostCall && !isSavingPostCall) {
                            void savePostCallConfig({ provider: 'whisper', model: postCallWhisperModel.name });
                        }
                    }}
                    onKeyDown={(event) => {
                        if (postCallWhisperModel && !isLoadingPostCall && !isSavingPostCall && (event.key === 'Enter' || event.key === ' ')) {
                            event.preventDefault();
                            void savePostCallConfig({ provider: 'whisper', model: postCallWhisperModel.name });
                        }
                    }}
                >
                    <div className="flex flex-wrap items-start justify-between gap-3">
                        <div className="flex min-w-0 items-start gap-3">
                            <Languages className="mt-0.5 h-5 w-5 shrink-0 text-violet-400" />
                            <div>
                                <div className="flex flex-wrap items-center gap-2">
                                    <h4 className="font-semibold">Whisper</h4>
                                    {recommendedPostCall === 'whisper' ? (
                                        <span className="rounded-full bg-emerald-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-emerald-500">
                                            {t('badgeRecommendedPostCall')}
                                        </span>
                                    ) : null}
                                    <span className="rounded-full bg-blue-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-blue-400">
                                        {t('badgeVocabularyHints')}
                                    </span>
                                </div>
                                <p className="mt-1 text-sm text-[var(--af-text-2)]">
                                    {t('whisperPostCallDescription')}
                                </p>
                            </div>
                        </div>
                        {effectivePostCallProvider === 'whisper' ? (
                            <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-blue-500/40 bg-blue-500/10 px-2.5 py-1 text-xs font-medium text-blue-400">
                                <CheckCircle2 className="h-3.5 w-3.5" /> {t('selectedForPostCall')}
                            </span>
                        ) : postCallWhisperModel ? (
                            <span className="rounded-full border border-[var(--af-border-strong)] px-2.5 py-1 text-xs font-medium text-[var(--af-text-2)]">
                                {t('clickToSelect')}
                            </span>
                        ) : null}
                    </div>
                    {postCallWhisperModel ? (
                        <p className="text-xs text-[var(--af-text-3)]">
                            {t('usesWhisperModel', { model: postCallWhisperModel.name })}
                        </p>
                    ) : (
                        <Button type="button" variant="outline" className="w-full" onClick={(event) => {
                            event.stopPropagation();
                            openWhisperManager();
                        }}>
                            {t('installWhisperModel')}
                        </Button>
                    )}
                </div>

                <div
                    className={`space-y-3 rounded-xl border p-4 transition-colors ${installedParakeetModel && !isLoadingPostCall && !isSavingPostCall ? 'cursor-pointer hover:border-[var(--af-accent)]' : ''} ${effectivePostCallProvider === 'parakeet'
                    ? 'border-[var(--af-accent)] bg-[var(--af-accent-soft)] ring-1 ring-blue-500/20'
                    : 'border-[var(--af-border-strong)] bg-[var(--af-panel-2)]'}`}
                    role={installedParakeetModel ? 'button' : undefined}
                    tabIndex={installedParakeetModel ? 0 : undefined}
                    aria-pressed={effectivePostCallProvider === 'parakeet'}
                    onClick={() => {
                        if (installedParakeetModel && !isLoadingPostCall && !isSavingPostCall) {
                            void savePostCallConfig({ provider: 'parakeet', model: installedParakeetModel.name });
                        }
                    }}
                    onKeyDown={(event) => {
                        if (installedParakeetModel && !isLoadingPostCall && !isSavingPostCall && (event.key === 'Enter' || event.key === ' ')) {
                            event.preventDefault();
                            void savePostCallConfig({ provider: 'parakeet', model: installedParakeetModel.name });
                        }
                    }}
                >
                    <div className="flex flex-wrap items-start justify-between gap-3">
                        <div className="flex min-w-0 items-start gap-3">
                            <Zap className="mt-0.5 h-5 w-5 shrink-0 text-amber-400" />
                            <div>
                                <div className="flex flex-wrap items-center gap-2">
                                    <h4 className="font-semibold">Parakeet</h4>
                                    <span className="rounded-full bg-emerald-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-emerald-500">
                                        {t('badgeFastAccurate')}
                                    </span>
                                </div>
                                <p className="mt-1 text-sm text-[var(--af-text-2)]">
                                    {t('parakeetPostCallDescription')}
                                </p>
                            </div>
                        </div>
                        {effectivePostCallProvider === 'parakeet' ? (
                            <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-blue-500/40 bg-blue-500/10 px-2.5 py-1 text-xs font-medium text-blue-400">
                                <CheckCircle2 className="h-3.5 w-3.5" /> {t('selectedForPostCall')}
                            </span>
                        ) : installedParakeetModel ? (
                            <span className="rounded-full border border-[var(--af-border-strong)] px-2.5 py-1 text-xs font-medium text-[var(--af-text-2)]">
                                {t('clickToSelect')}
                            </span>
                        ) : (
                            <span className="text-xs text-[var(--af-text-3)]">{t('installParakeetAbove')}</span>
                        )}
                    </div>
                </div>

                <div
                    className={`space-y-3 rounded-xl border p-4 transition-colors ${installedGigaamModel && !isLoadingPostCall && !isSavingPostCall ? 'cursor-pointer hover:border-[var(--af-accent)]' : ''} ${gigaamV3Selected
                    ? 'border-[var(--af-accent)] bg-[var(--af-accent-soft)] ring-1 ring-blue-500/20'
                    : 'border-[var(--af-border-strong)] bg-[var(--af-panel-2)]'}`}
                    role={installedGigaamModel ? 'button' : undefined}
                    tabIndex={installedGigaamModel ? 0 : undefined}
                    aria-pressed={gigaamV3Selected}
                    onClick={() => {
                        if (installedGigaamModel && !isLoadingPostCall && !isSavingPostCall) {
                            void savePostCallConfig({ provider: 'gigaam', model: installedGigaamModel.name });
                        }
                    }}
                    onKeyDown={(event) => {
                        if (installedGigaamModel && !isLoadingPostCall && !isSavingPostCall && (event.key === 'Enter' || event.key === ' ')) {
                            event.preventDefault();
                            void savePostCallConfig({ provider: 'gigaam', model: installedGigaamModel.name });
                        }
                    }}
                >
                    <div className="flex flex-wrap items-start justify-between gap-3">
                        <div className="flex min-w-0 items-start gap-3">
                            <Languages className="mt-0.5 h-5 w-5 shrink-0 text-sky-400" />
                            <div>
                                <div className="flex flex-wrap items-center gap-2">
                                    <h4 className="font-semibold">GigaAM v3</h4>
                                    {recommendedPostCall === 'gigaam' ? (
                                        <span className="rounded-full bg-emerald-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-emerald-500">
                                            {t('badgeRecommendedPostCall')}
                                        </span>
                                    ) : (
                                        <span className="rounded-full bg-sky-500/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-sky-400">
                                            {t('gigaamBadge')}
                                        </span>
                                    )}
                                </div>
                                <p className="mt-1 text-sm text-[var(--af-text-2)]">
                                    {t('gigaamPostCallDescription')}
                                </p>
                            </div>
                        </div>
                        {gigaamV3Selected ? (
                            <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-blue-500/40 bg-blue-500/10 px-2.5 py-1 text-xs font-medium text-blue-400">
                                <CheckCircle2 className="h-3.5 w-3.5" /> {t('selectedForPostCall')}
                            </span>
                        ) : installedGigaamModel ? (
                            <span className="rounded-full border border-[var(--af-border-strong)] px-2.5 py-1 text-xs font-medium text-[var(--af-text-2)]">
                                {t('clickToSelect')}
                            </span>
                        ) : (
                            <span className="text-xs text-[var(--af-text-3)]">{t('installGigaamAbove')}</span>
                        )}
                    </div>
                </div>

                <GigaamModelManager
                    version="v4"
                    isSelected={gigaamV4Selected}
                    disabled={isLoadingPostCall || isSavingPostCall}
                    onSelect={(model) => savePostCallConfig({ provider: 'gigaam', model })}
                    onDeleted={() => void refreshInstalledModels()}
                />

                <div className="min-h-5 space-y-2 text-xs">
                    {postCallModelMissing ? (
                        <p className="flex items-start gap-1.5 text-amber-500">
                            <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" /> {t('postCallModelMissing')}
                        </p>
                    ) : null}
                    {postCallError ? (
                        <span className="text-red-500">{postCallError}</span>
                    ) : postCallSaved ? (
                        <span className="inline-flex items-center gap-1 text-emerald-600"><Check className="h-3.5 w-3.5" /> {t('postCallDefaultSaved')}</span>
                    ) : postCallConfig.provider === 'live' ? (
                        <span className="text-[var(--af-text-3)]">{t('postCallFollowsLive')}</span>
                    ) : (
                        <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            disabled={isLoadingPostCall || isSavingPostCall}
                            onClick={() => void savePostCallConfig(DEFAULT_POST_CALL_CONFIG)}
                        >
                            {t('postCallUseLive')}
                        </Button>
                    )}
                </div>

                <details
                    open={whisperManagerOpen}
                    onToggle={(event) => setWhisperManagerOpen(event.currentTarget.open)}
                    className="group rounded-lg border border-[var(--af-border-strong)] bg-[var(--af-panel-2)]"
                >
                    <summary className="flex cursor-pointer list-none items-center justify-between gap-3 px-4 py-3 text-sm font-medium">
                        <span>{t('manageWhisperModels')}</span>
                        <ChevronDown className="h-4 w-4 text-muted-foreground transition-transform group-open:rotate-180" />
                    </summary>
                    <div className={`border-t border-[var(--af-border)] bg-[var(--af-panel-2)] px-4 py-4 ${isSavingPostCall ? 'pointer-events-none opacity-70' : ''}`}>
                        <ModelManager
                            selectedModel={effectivePostCallProvider === 'whisper' ? effectivePostCallModel : undefined}
                            onModelSelect={handlePostCallWhisperSelect}
                            autoSave={false}
                        />
                    </div>
                </details>
            </section>

            <section className={`space-y-3 rounded-xl border border-[var(--af-border)] bg-[var(--af-panel-2)] p-4 text-[var(--af-text)] ${whisperIsActive ? '' : 'opacity-60'}`}>
                <div className="flex items-start gap-3">
                    <BookOpen className={`mt-0.5 h-4 w-4 shrink-0 ${whisperIsActive ? 'text-blue-500' : 'text-muted-foreground'}`} />
                    <div className="min-w-0 flex-1">
                        <div className="flex flex-wrap items-center gap-2">
                            <Label htmlFor="whisper-vocabulary" className="text-sm font-medium">{t('globalVocabularyHints')}</Label>
                            {!whisperIsActive && (
                                <span className="rounded-full border border-border px-2 py-0.5 text-[10px] font-medium uppercase tracking-wide">{t('whisperOnly')}</span>
                            )}
                        </div>
                        <p className="mt-1 text-xs text-muted-foreground">
                            {whisperIsActive
                                ? t('vocabularyActiveDescription')
                                : t('vocabularyInactiveDescription')}
                        </p>
                    </div>
                </div>
                <Textarea
                    id="whisper-vocabulary"
                    value={vocabulary}
                    onChange={(event) => {
                        vocabularyRevisionRef.current += 1;
                        setVocabulary(event.target.value);
                        setVocabularySaved(false);
                        setVocabularyError(null);
                    }}
                    maxLength={1000}
                    rows={5}
                    disabled={isSavingVocabulary || !whisperIsActive}
                    placeholder={'Talkkeeper\nTauri\nKubernetes\nOKR'}
                    className="resize-y"
                />
                <div className="flex items-center justify-between gap-3">
                    <div className="min-h-5 text-xs">
                        {vocabularyError ? (
                            <span className="text-red-500">{vocabularyError}</span>
                        ) : vocabularySaved ? (
                            <span className="inline-flex items-center gap-1 text-emerald-600"><Check className="h-3.5 w-3.5" /> {t('vocabularySaved')}</span>
                        ) : (
                            <span className="text-muted-foreground">{t('vocabularyCharacters', { count: vocabulary.length })}</span>
                        )}
                    </div>
                    <Button type="button" size="sm" onClick={saveVocabulary} disabled={isSavingVocabulary || !whisperIsActive}>
                        {isSavingVocabulary && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
                        {t('saveVocabulary')}
                    </Button>
                </div>
            </section>
        </div>
    );
}
