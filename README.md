# Copilot Bridge Atlas

A Desktop app connecting Codex/Claude → GitHub Copilot.

## Install and connect

1. Open **Settings → Accounts** to sign in to GitHub.
2. Then **Settings → Models** to refresh your models.
3. In **Settings → Models**, explicitly map Sonnet, Opus, Haiku, and Fable above **Enabled models**.
4. Turn on the proxy switch (right top).
5. Open **Connect**, review the guidance, and apply it yourself.
6. Reload Codex/Claude so it loads the selected settings.

## Update ~/.codex/AGENTS.md

Update that section so Codex uses its built-in web search tool on any model:

```
## Codex provider and web search

I use Codex via [Copilot Bridge Atlas](https://github.com/Alan-s-projects/copilot-bridge-atlas) for LLM calls through my GitHub Copilot subscription.

Built-in Codex web search works across all models (including GPT-6 and Chat-bridged models like Gemini 4): Atlas bridges `/v1/alpha/search` onto GitHub Copilot `/responses` `web_search` and returns grounded results with source citations.
```
