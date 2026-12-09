# Webhooks

Webhooks notify your endpoints when batch events occur.

> **Headless & CI credentials:** API keys are managed in the web console at [app.doubleword.ai](https://app.doubleword.ai). For automated pipelines and headless workloads, prefer OIDC workload federation (`DW_API_KEY` / `--api-key`) or `dw auth token` for local coding agents.

### Create a Webhook

```bash
dw webhooks create --url https://example.com/webhook
```

With specific events:

```bash
dw webhooks create --url https://example.com/webhook --events "batch.completed,batch.failed"
```

With a description:

```bash
dw webhooks create --url https://example.com/webhook --description "Notify Slack on batch completion"
```

The webhook signing secret is shown once at creation time. Use it to verify webhook payloads.

### List Webhooks

```bash
dw webhooks list
```

### Delete a Webhook

```bash
dw webhooks delete <webhook-id>
dw webhooks delete <webhook-id> --yes  # Skip confirmation
```

### Rotate Signing Secret

```bash
dw webhooks rotate-secret <webhook-id>
```

Generates a new signing secret. The old secret stops working immediately.
