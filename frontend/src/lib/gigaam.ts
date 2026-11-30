import { invoke } from '@tauri-apps/api/core';
import { logFailure } from './failure';

export const GIGAAM_MODEL_NAME = 'gigaam-v3-e2e-rnnt-int8';
export const GIGAAM_V4_MODEL_NAME = 'gigaam-v4-e2e-rnnt-int8';
export const GIGAAM_MODELS = {
    v3: { name: GIGAAM_MODEL_NAME, title: 'GigaAM v3', sizeMb: 215 },
    v4: { name: GIGAAM_V4_MODEL_NAME, title: 'GigaAM v4', sizeMb: 243 },
} as const;

export interface GigaamModelStatus {
    name: string;
    installed: boolean;
    partial: boolean;
    downloading: boolean;
    progress: number;
    loaded: boolean;
    sizeMb: number;
    path: string;
}

export async function getInstalledGigaamModels() {
    const statuses = await Promise.all(Object.values(GIGAAM_MODELS).map(async (model) => {
        try {
            const status = await invoke<GigaamModelStatus>('gigaam_get_model_status', { modelName: model.name });
            return status.installed && !status.downloading ? { ...model, sizeMb: status.sizeMb } : null;
        } catch (error) {
            logFailure('gigaam-model-status', error);
            return null;
        }
    }));
    return statuses.filter((model) => model !== null);
}
