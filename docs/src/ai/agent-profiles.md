---
title: Agent Profiles - Zed
description: Configure Zed Agent profiles for model selection, built-in tool availability, and MCP tool availability.
---

# Agent Profiles

Agent profiles control how the [Zed Agent](./zed-agent.md) behaves in a thread. A profile can set a default model and choose which [built-in tools](./tools.md) and MCP tools are available.

Profiles do not decide whether a tool call is allowed automatically. Use [Tool Permissions](./tool-permissions.md) to control allow, deny, and confirm behavior.

## Built-in Profiles {#built-in-profiles}

Praxis includes these built-in profiles:

- `Build`: enables every tool. Threads use it unless `agent.default_profile` names another profile.
- `Write`: enables tools for reading, editing, and running commands.
- `Ask`: focuses on read-only codebase questions.
- `Minimal`: uses no project tools.

Planning is not a profile. A native-agent thread switches between [Plan and Build modes](./architect.md#plan-and-build-modes) as the task needs. Plan mode permits only read-only tools, and Build mode permits the tools the active profile enables.

## Untrusted Projects {#untrusted-projects}

Until you trust a project, the built-in profiles offer the agent no tools, and a profile you wrote or changed offers only the tools that are safe in an untrusted project.

## Switch Profiles {#switch-profiles}

Picking a profile in the [Agent Panel](./agent-panel.md) also saves it as `agent.default_profile`, so new threads start with it. To change it for the current thread only, pick it with {#kb menu::SecondaryConfirm}; see [Changing Models](./agent-panel.md#changing-models).

Cycling profiles with {#kb agent::CycleModeSelector} only changes the current thread.

## Configure Profiles {#configure-profiles}

Choose **Profiles** from the Agent Panel's options menu, or run {#action agent::ManageProfiles} from the command palette.

From the profile modal, you can:

- create a custom profile
- fork an existing profile
- configure a profile default model
- configure built-in tools
- configure MCP tools
- delete custom profiles

## Profiles and Settings {#settings}

Profiles are stored under `agent.profiles` in your settings.

```json [settings]
{
  "agent": {
    "profiles": {
      "ask": {
        "name": "Ask",
        "tools": {
          "read_file": true,
          "grep": true,
          "terminal": false,
          "edit_file": false
        },
        "enable_all_context_servers": false,
        "context_servers": {},
        "default_model": {
          "provider": "zed.dev",
          "model": "claude-sonnet-4-5"
        }
      }
    }
  }
}
```

The exact model IDs and provider IDs depend on your configured [LLM Providers](./llm-providers.md).

## Profiles vs. Tool Permissions {#profiles-vs-tool-permissions}

| Setting          | Controls                                                              | Example                                   |
| ---------------- | --------------------------------------------------------------------- | ----------------------------------------- |
| Agent profile    | Whether a tool is available in a profile                              | Disable `terminal` in a read-only profile |
| Tool permissions | Whether a permission-gated tool call is allowed, denied, or confirmed | Always confirm `terminal` commands        |

If a tool is not available in the active profile, the Zed Agent cannot use it. If the tool is available and permission-gated, [Tool Permissions](./tool-permissions.md) still controls whether the tool call requires approval.

## Agent Path Boundaries {#agent-path-boundaries}

Agent profiles apply to the Zed Agent. External Agents and [Terminal Threads](./terminal-threads.md) do not use Zed Agent profiles unless their integration explicitly supports similar behavior.
