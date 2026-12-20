# Model providers

A provider connects Doozers to a model API. Agents name a model as `<provider>/<model id>`, for
example `anthropic/claude-opus-5-5`.

You add and change providers on the [Model providers](web.md#model-providers) page of the web UI,
while Doozers runs. Choose a plugin, name the provider, and fill in the plugin's settings. The
tables below list the settings of each plugin. The key is the setting's name, which
[`doozers.toml`](configuration.md#providers) uses when it imports a provider.

API keys and header values are secrets. Doozers keeps them encrypted and never shows them again.

## Anthropic

The built-in `anthropic` component talks to the Anthropic Messages API.

To add it, choose the `anthropic` plugin, name the provider `anthropic`, and enter the API key.

| Key                 | Default                     | Meaning                                                        |
| ------------------- | --------------------------- | -------------------------------------------------------------- |
| `api_key`           | required                    | The API key                                                    |
| `base_url`          | `https://api.anthropic.com` | The API root without `/v1`, such as a gateway's. It may be `http` |
| `anthropic_version` | `2023-06-01`                | The `anthropic-version` header                                 |
| `beta`              | `[]`                        | Beta feature names, sent in the `anthropic-beta` header        |
| `max_tokens`        | the model's maximum         | Default output limit (16384 for unknown models)                |

Doozers sends images (JPEG, PNG, GIF, WebP) and PDFs to the model. Other attachments reach it only
as a text reference.

Without a reasoning budget, thinking is turned off on models that allow it. Claude Opus 5.5, Sonnet
5.5, Fable, and Mythos always think.

## OpenAI-compatible

The built-in `openai` component talks to any server with an OpenAI-compatible Chat Completions API.
That includes most gateways and these servers:

- OpenAI
- OpenRouter
- Ollama
- vLLM
- llama.cpp

Add one provider per server, with the `openai` plugin:

- **OpenAI:** name it `openai`, and enter the API key. The base URL defaults to OpenAI's.
- **OpenRouter:** name it `openrouter`, set the base URL to `https://openrouter.ai/api/v1`, and
  enter the API key. Add the extra headers `HTTP-Referer` and `X-Title`, one `Name: value` per line,
  if you want OpenRouter to credit your app.
- **Ollama:** name it `ollama`, and set the base URL to `http://localhost:11434/v1`. Leave the API
  key empty. Describe your models in the Models section, as
  [Describing your models](#describing-your-models) says.

| Key              | Default                         | Meaning                                                                            |
| ---------------- | ------------------------------- | ---------------------------------------------------------------------------------- |
| `api_key`        | none                            | Sent as a bearer token; local servers such as Ollama need none                     |
| `base_url`       | `https://api.openai.com/v1`     | The API root including `/v1`; may be `http`                                        |
| `dialect`        | from the `base_url` host        | `openai`, `openrouter`, or `generic`                                               |
| `headers`        | none                            | Extra headers for every request, such as OpenRouter's `HTTP-Referer` and `X-Title` |
| `max_tokens`     | the server's default            | Default output limit                                                               |
| `media_types`    | see [Attachments](#attachments) | Attachment types the models accept                                                 |
| `context_window` | reported by the server          | The models' context window in tokens, for compaction                               |
| `reasoning`      | `false`                         | Whether the models reason; reasoning settings are sent only to models that do      |
| `models`         | none                            | The Models section: per-model `max_tokens`, `media_types`, `context_window`, and `reasoning` |

The settings of a model in the Models section override the provider's settings for that model.

The dialect is `openai` for `api.openai.com`, `openrouter` for `openrouter.ai`, and `generic`
otherwise. Set `dialect` when a proxy sits in front of OpenAI or OpenRouter.

A provider that you set up has no limit on its `base_url`: it can be `localhost` or an address on
your LAN, as in the Ollama example. A provider that a user creates can reach only public addresses,
over `https`. [`[core] user_networks`](configuration.md#user_networks) allows more networks.

Without a reasoning budget, Doozers sends no reasoning settings, and each model reasons as it does
by default.

### Describing your models

OpenAI and Ollama report only their model ids. Add a row to the Models section for each model, and
set its context window, media types, and whether it reasons.

OpenRouter reports context windows, output limits, and which models take images, PDFs, or audio.

### Attachments

Without `media_types`, OpenAI and OpenRouter models get JPEG, PNG, GIF, and WebP images. Other
servers get no attachments, since vision support varies by local model.

`media_types` may list:

- image types, such as `image/png`
- `audio/wav` and `audio/mpeg`
- `application/pdf`

**List only types the model accepts.** A model that can't take an image fails every later request in
the conversation.

Attachments a model doesn't take reach it only as a text reference.

## Provider plugins

A provider plugin connects Doozers to a model API that has no built-in component. An admin defines
the plugin in [`doozers.toml`](configuration.md#providers), and you
[write one](writing-a-plugin.md#writing-a-provider) for an API of your own.

To add a provider of a plugin, choose the plugin on the [Model providers](web.md#model-providers)
page, name the provider, and fill in the settings the form lists. The plugin declares them, so the
form differs for each plugin. Doozers keeps secret settings encrypted and never shows them again.
The provider's models are the ones the plugin reports, and agents name them like any other model, as
`<provider>/<model id>`.

Each provider runs its own copy of a launched plugin, or its own connection to a remote plugin. The
provider's page shows whether it is starting, running, or restarting after a failure, with the last
error. A turn on a model of a provider that isn't running fails with the reason. When Doozers
starts, it runs no turn until the plugins have had their first chance to start, so a message you
sent before a restart gets its reply once they are up.

Your own providers and the list of who may use a global provider work as for the built-in
components. **The address limit on a user's providers doesn't cover a plugin.** A plugin makes its
own connections, within the sandbox its table in `doozers.toml` grants, and
[`[core] user_networks`](configuration.md#user_networks) has no effect on it.

## Providers of a user's own

A user agent can name a provider that belongs to its owner. You write it `my:<provider>/<model>`,
for example `my:ollama/qwen3:8b`. A global agent can't use one, and another user's agents can't
either. A user's provider can only reach public HTTPS addresses.

If the provider doesn't exist or is disabled, or its owner is disabled, the agent's page lists the
model and the agent's turns fail with the reason. A disabled user's providers stop, including the
plugin that runs one, and start again when an admin enables the user.

## Who may use a global provider

Global agents use any global provider, whoever is talking to them. The agents that users make for
themselves use a global provider only if their owner may. By default every user may. On a provider's
edit form, an admin can choose **Only the users ticked below** and tick the users.
[Model providers](web.md#model-providers) describes the form.

A user who may not use a provider can still name it in an agent. The agent's page lists the model,
and the agent's turns fail with the reason, until the user changes the model or an admin adds them.
The provider no longer shows up in the model suggestions of that user's forms. Removing a user takes
them off every list, and removing a provider deletes its list.

The choice only covers the agents users make for themselves. A user's own providers, which
[Providers of a user's own](#providers-of-a-users-own) describes, belong to that user alone.

## Starting from doozers.toml

On the first start, Doozers imports each `[provider.<name>]` table of `doozers.toml` as a provider
with the table's name, so an install that had providers keeps them, with the same names and history.
The [configuration](configuration.md#providers) describes the `[provider.<name>]` tables. After
that, change the providers on the web page.
