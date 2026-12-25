/**
 * proxi provider
 *
 * Lists the models a running proxi gateway serves and offers them in pi as the "proxi" provider. Claude models
 * use proxi's Anthropic Messages endpoint and every other model its Responses endpoint, so each reaches its
 * upstream untranslated.
 *
 * `/login` → "Sign in with an API key" → proxi asks for the gateway's URL and client key. Without a login, the
 * provider is configured only when PROXI_API_KEY is set; PROXI_URL then names the gateway, else proxi on this
 * machine. A gateway without client keys takes a login with an empty key.
 */

import {
	anthropicMessagesApi,
	getModels,
	openAIResponsesApi,
	type ApiKeyCredential,
	type Model,
	type ProviderStreams,
} from "@earendil-works/pi-ai/compat";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const DEFAULT_URL = "http://127.0.0.1:7769";
// Subscriptions are not billed per token, so pi should not show API prices.
const FREE = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };
const LEVELS = ["minimal", "low", "medium", "high", "xhigh", "max"] as const;
// How old the list may get before a finished run asks proxi again.
const STALE_MS = 5 * 60 * 1000;

/** An entry from proxi's /v1/models. */
interface Listed {
	id: string;
	display_name?: string;
	owned_by?: string;
	input_modalities?: string[] | null;
	context_length?: number | null;
	max_completion_tokens?: number | null;
	thinking?: boolean | { levels?: string[]; zero_allowed?: boolean; max?: number } | null;
}

/** proxi did not answer, as opposed to answering with an error. */
class Unreachable extends Error {}

/** Where proxi is and the key it takes. */
interface Gateway {
	url: string;
	key?: string;
}

// pi's own metadata for these models: thinking levels, prompt caching, image limits, and API quirks.
const known = new Map<string, Model<any>>();
for (const vendor of ["anthropic", "openai", "google"] as const) {
	for (const model of getModels(vendor) as Model<any>[]) known.set(`${vendor}/${model.id}`, model);
}

function normalize(url: string): string {
	return url.trim().replace(/\/+$/, "");
}

/** Each value from the stored login, else the environment, else proxi on this machine. */
function gateway(credential?: ApiKeyCredential): Gateway {
	return {
		url: normalize(credential?.env?.PROXI_URL || process.env.PROXI_URL || DEFAULT_URL),
		// A stored login (even keyless, with an empty key) takes precedence over PROXI_API_KEY from the environment.
		key: credential ? credential.key || undefined : process.env.PROXI_API_KEY || undefined,
	};
}

/** A stored login, or a key from the environment. */
function configured(credential?: ApiKeyCredential): boolean {
	return Boolean(credential || process.env.PROXI_API_KEY);
}

function isClaude(listed: Listed): boolean {
	return listed.owned_by === "anthropic" || listed.id.startsWith("claude-");
}

function isGoogle(listed: Listed): boolean {
	return listed.owned_by === "google" || listed.id.startsWith("gemini-");
}

function entry(listed: Listed, url: string): Model<any> {
	const claude = isClaude(listed);
	const api = claude ? "anthropic-messages" : "openai-responses";
	const baseUrl = claude ? url : `${url}/v1`;
	const vendor = claude ? "anthropic" : isGoogle(listed) ? "google" : "openai";
	const base = known.get(`${vendor}/${listed.id}`);
	// Pi accepts text and images, even when the upstream also lists audio.
	const input = listed.input_modalities?.filter((kind) => kind === "text" || kind === "image");
	const thinking = typeof listed.thinking === "object" ? listed.thinking : undefined;
	const levels = thinking?.levels ?? [];
	const thinkingLevelMap = { ...base?.thinkingLevelMap };
	if (levels.length > 0 && (!base || vendor === "google")) {
		for (const level of LEVELS) thinkingLevelMap[level] = levels.includes(level) ? level : null;
	}
	if (thinking?.zero_allowed === false) thinkingLevelMap.off = null;
	const common = {
		input: input?.length ? input : base?.input ?? ["text", "image"],
		id: listed.id,
		name: listed.display_name || base?.name || listed.id,
		api,
		provider: "proxi",
		baseUrl,
		cost: FREE,
		contextWindow: listed.context_length || base?.contextWindow || 128000,
		maxTokens: listed.max_completion_tokens || base?.maxTokens || 32000,
	};
	if (base) {
		// Fallbacks name the vendor's own provider, which would leave proxi.
		const { allowedFallbackModels: _, ...compat } = (base.compat ?? {}) as Record<string, unknown>;
		return {
			...common,
			reasoning: base.reasoning,
			compat,
			thinkingLevelMap: vendor === "google" && levels.length ? thinkingLevelMap : base.thinkingLevelMap,
			promptCache: base.promptCache,
			inputLimits: base.inputLimits,
		} as Model<any>;
	}
	return {
		...common,
		reasoning: listed.thinking === true || levels.length > 0 || Boolean(thinking?.max),
		...(Object.keys(thinkingLevelMap).length > 0 ? { thinkingLevelMap } : {}),
	} as Model<any>;
}

async function load({ url, key }: Gateway, signal?: AbortSignal): Promise<Model<any>[]> {
	const timeout = AbortSignal.timeout(5000);
	let response: Response;
	try {
		response = await fetch(`${url}/v1/models`, {
			headers: key ? { authorization: `Bearer ${key}` } : {},
			signal: signal ? AbortSignal.any([signal, timeout]) : timeout,
		});
	} catch (error) {
		if (signal?.aborted) throw error;
		throw new Unreachable(`could not reach proxi at ${url}`);
	}
	if (response.status === 401) throw new Error(`proxi at ${url} did not accept the API key`);
	if (!response.ok) throw new Error(`proxi model list returned ${response.status}`);
	const body = (await response.json()) as { data?: Listed[] };
	return (body.data ?? []).map((listed) => entry(listed, url));
}

/** Sends each request to the URL the current login names, even if the model was listed under another. */
function routed(streams: ProviderStreams, path: string): ProviderStreams {
	const at = (model: Model<any>, env?: Record<string, string>) => ({
		...model,
		baseUrl: `${env?.PROXI_URL ?? model.baseUrl.replace(/\/v1$/, "")}${path}`,
	});
	return {
		stream: (model, context, options) => streams.stream(at(model, options?.env), context, options),
		streamSimple: (model, context, options) => streams.streamSimple(at(model, options?.env), context, options),
	};
}

export default function (pi: ExtensionAPI) {
	let models: Model<any>[] = [];
	let restored = false;
	let isConfigured = Boolean(process.env.PROXI_API_KEY);
	// pi reads model lists from the network only in interactive sessions, but proxi is usually local and cheap to
	// ask, so every run reads the list once.
	let fetchedAt = 0;
	let refreshing = false;
	const anthropic = routed(anthropicMessagesApi(), "");
	const openai = routed(openAIResponsesApi(), "/v1");

	pi.registerProvider({
		id: "proxi",
		name: "proxi",
		baseUrl: DEFAULT_URL,
		auth: {
			apiKey: {
				name: "proxi",
				async login(interaction) {
					const url = normalize(
						(await interaction.prompt({
							type: "text",
							message: `Enter proxi BASE URL (default ${DEFAULT_URL})`,
						})) || DEFAULT_URL,
					);
					const key = (
						await interaction.prompt({
							type: "secret",
							message: "Enter proxi API KEY",
						})
					).trim();
					// A rejected key fails here rather than on the first request. A gateway that is not running yet
					// does not stop the login; its models load on a later run.
					try {
						models = await load({ url, key: key || undefined }, interaction.signal);
						fetchedAt = Date.now();
					} catch (error) {
						if (!(error instanceof Unreachable)) throw error;
					}
					isConfigured = true;
					return { type: "api_key", ...(key ? { key } : {}), env: { PROXI_URL: url } };
				},
				// A gateway with client keys refuses requests without one, so only a login or PROXI_API_KEY
				// configures the provider.
				async resolve({ credential }) {
					isConfigured = configured(credential);
					if (!isConfigured) return undefined;
					const { url, key } = gateway(credential);
					return {
						// pi's Anthropic client requires some key; a gateway without [keys] ignores it.
						auth: { apiKey: key ?? "proxi" },
						env: { PROXI_URL: url },
						source: credential ? `${url} (stored login)` : `${url} (PROXI_API_KEY)`,
					};
				},
			},
		},
		getModels: () => models,
		// A failed refresh throws, so pi keeps the models it already has.
		async refreshModels(context) {
			if (!restored && context.stored) {
				const stored = context.stored.models.filter((model) => model.provider === "proxi") as Model<any>[];
				await context.publish({ update: () => (models = stored) });
			}
			restored = true;
			const offline = process.env.PI_OFFLINE !== undefined;
			if ((!context.allowNetwork && (fetchedAt > 0 || offline)) || context.signal.aborted) return;
			const credential = context.credential?.type === "api_key" ? context.credential : undefined;
			isConfigured = configured(credential);
			if (!isConfigured) return;
			const listed = await load(gateway(credential), context.signal);
			if (context.signal.aborted) return;
			fetchedAt = Date.now();
			await context.publish({
				persist: { models: listed, checkedAt: Date.now() },
				update: () => (models = listed),
			});
		},
		stream: (model, context, options) =>
			(model.api === "anthropic-messages" ? anthropic : openai).stream(model, context, options),
		streamSimple: (model, context, options) =>
			(model.api === "anthropic-messages" ? anthropic : openai).streamSimple(model, context, options),
	});

	// pi's RPC mode, which T3 Code uses, reads model lists only when it starts, so a long session would miss a model
	// proxi starts serving later. A finished run asks again once the list is a few minutes old.
	pi.on("agent_end", (_event, ctx) => {
		if (!isConfigured || refreshing || process.env.PI_OFFLINE !== undefined || Date.now() - fetchedAt < STALE_MS)
			return;
		refreshing = true;
		void ctx.modelRegistry
			.refresh({ providers: ["proxi"], allowNetwork: true, signal: AbortSignal.timeout(10_000) })
			.catch(() => {})
			.finally(() => (refreshing = false));
	});
}
