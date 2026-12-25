import { DEFAULT_CONFIG, type MiserConfig } from "@miser/config";

export async function loadConfig(configPath?: string): Promise<MiserConfig> {
  let fileConfig: Record<string, unknown> = {};
  const candidates = configPath !== undefined ? [configPath] : [
    "./miser.yaml",
    "./miser.json",
    new URL("../../../miser.yaml", import.meta.url),
  ];
  for (const path of candidates) {
    const file = Bun.file(path);
    if (configPath === undefined && !(await file.exists())) continue;
    try {
      const text = await file.text();
      const config: unknown = String(path).endsWith(".json") ? JSON.parse(text) : Bun.YAML.parse(text);
      if (!config || typeof config !== "object" || Array.isArray(config)) throw new Error();
      fileConfig = config as Record<string, unknown>;
      break;
    } catch {
      throw new Error(`Cannot read a valid configuration from ${path}`);
    }
  }

  const merged = deepMerge(
    structuredClone(DEFAULT_CONFIG) as unknown as Record<string, unknown>,
    fileConfig
  ) as unknown as MiserConfig;

  merged.openrouter.api_key = resolveEnv(merged.openrouter.api_key) ?? "";
  merged.classifier.local_llm.api_key = resolveEnv(merged.classifier.local_llm.api_key);
  merged.classifier.cloud_llm.api_key = resolveEnv(merged.classifier.cloud_llm.api_key);

  if (!merged.openrouter.api_key) merged.openrouter.api_key = process.env.OPENROUTER_API_KEY ?? "";
  if (!merged.classifier.cloud_llm.api_key) {
    merged.classifier.cloud_llm.api_key = process.env.OPENROUTER_API_KEY ?? "";
  }
  merged.server.api_key = resolveEnv(merged.server.api_key) || process.env.MISER_API_KEY;

  return merged;
}

function resolveEnv(value?: string): string | undefined {
  if (!value) return value;
  const match = value.match(/^\{env:([A-Z0-9_]+)\}$/i);
  return match ? process.env[match[1]] ?? "" : value;
}

function deepMerge(
  defaults: Record<string, unknown>,
  override: Record<string, unknown>
): Record<string, unknown> {
  const result: Record<string, unknown> = { ...defaults };
  for (const [key, overrideValue] of Object.entries(override)) {
    const defaultValue = defaults[key];
    if (
      overrideValue &&
      typeof overrideValue === "object" &&
      !Array.isArray(overrideValue) &&
      defaultValue &&
      typeof defaultValue === "object" &&
      !Array.isArray(defaultValue)
    ) {
      result[key] = deepMerge(
        defaultValue as Record<string, unknown>,
        overrideValue as Record<string, unknown>
      );
    } else {
      result[key] = overrideValue;
    }
  }
  return result;
}
