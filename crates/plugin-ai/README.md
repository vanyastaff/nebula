# nebula-plugin-ai

The first-party **`ai`** plugin: a language model as a resource, and the action
that has it fill in a form. A workflow gives a model a letter and gets the amount,
the date and the urgency as values that the next node can use.

| Key | Kind | What it is |
|-----|------|------------|
| `ai.model` | resource | One language model: the service that runs it, its limits, at most one credential |
| `ai.ask` | action | Has an `ai.model` fill in fields, and checks what it filled in |

The credential types come from the plugin `core`, which this one depends on.

## `ai.model`

| Setting | Default | |
|---|---|---|
| `api` | required | `anthropic_messages`, or `openai_chat` for OpenAI and every service or local server with the same interface |
| `model` | required | The name of the model, as the service spells it |
| `base_url` | the provider's own | Address without the path of the interface: `https://api.anthropic.com`, `https://api.openai.com/v1`. `https`, or `http` for a loopback host |
| `max_output_tokens` | `16000` | For one answer, with what the model thinks before it |
| `request_timeout_ms` | `120000` | For one answer |
| `structured_output` | `true` | The service gets the fields as a JSON schema that it keeps the answer to. Turn it off for a model without that; the schema is then part of the prompt |

Bind at most one credential, or none for a server that asks for none:

| Slot | `anthropic_messages` | `openai_chat` |
|---|---|---|
| `api_key` | the key in `X-API-Key` | `Authorization: Bearer …` |
| `bearer_token` | `Authorization: Bearer …` | `Authorization: Bearer …` |

## `ai.ask`

```json
{
  "instructions": "Read the letter and say what has to be paid.",
  "context": {"letter": "Please pay 40 EUR by the end of the year."},
  "fields": [
    {"name": "amount", "label": "Amount in EUR", "type": "decimal", "required": true},
    {"name": "due", "label": "Due", "type": "date"}
  ]
}
```

gives

```json
{
  "values": {"amount": "40.00", "due": "2026-12-31"},
  "usage": {"input_tokens": 412, "output_tokens": 31}
}
```

`fields` is the form that `core.ask` shows to a person, with the same kinds and
limits. The model is told the limits, and its answer passes the same check:
`values` has every field, `null` where the model gave nothing. Leave a field
optional if the context may not say it, or the model has to guess.

`instructions` come from the author of the workflow. Put data into `context`: the
model is told not to follow instructions in it.

| What happens | Result |
|---|---|
| The answer does not fit the fields | The model is told what is wrong and asked again, three times in all. Then the node fails |
| The model declines, or its answer does not fit into `max_output_tokens` | The node fails |
| `400`, `401`, `403`, `404`, `413`, `422` | The node fails; the run says what to check |
| `429`, `5xx`, no answer | The same question is sent again, three times in all. Then the node fails, and a retry policy may repeat it |

An answer is recorded before the node uses it. A run that goes on after a crash or
on another server takes the recorded answer and does not ask again, so the model
does not change its mind.

## Security

- `instructions`, `context` and the fields leave for the service of the model.
  Nothing else of the workflow does.
- A model can be talked into a wrong answer by the text it reads. The check keeps
  the answer to the form; it does not make it true. Let a person confirm with
  `core.ask` before money moves, with the values as its `proposal`.
- The credential goes to the origin of the base URL only. Whoever may bind a
  credential to a row also chooses that address.
- A row connects to public addresses only. `NEBULA_HTTP_PRIVATE_NETWORK=allow` on
  the server and on `nebula-worker` lifts that, which a model on your own machine
  needs.
- Prompts, answers and the messages of a service are never logged and do not
  appear in an error.

## Limits

`instructions` and `context` have at most 64 KiB each. The model gets text only: no
files, no tools, no conversation over several nodes.
