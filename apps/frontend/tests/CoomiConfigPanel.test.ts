import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, shallowMount } from "@vue/test-utils";

const api = vi.hoisted(() => ({
  fetchAgentCoomiConfig: vi.fn(),
  fetchAgentCoomiModels: vi.fn(),
  updateAgentCoomiConfig: vi.fn()
}));

const agentStore = vi.hoisted(() => ({
  refreshCoomiStatus: vi.fn()
}));

vi.mock("@/api/agent", () => api);
vi.mock("@/stores/agent", () => ({ useAgentStore: () => agentStore }));

import CoomiConfigPanel from "@/components/CoomiConfigPanel.vue";

const initialConfig = {
  version: 1,
  active: "primary",
  providers: {
    primary: {
      type: "openai",
      display: "Primary",
      api_key: "primary-key",
      base_url: "https://primary.example/v1",
      model: "primary-model",
      tool_protocol: "native"
    },
    secondary: {
      type: "generic",
      display: "Secondary",
      api_key: "secondary-key",
      base_url: "https://secondary.example/v1",
      model: "secondary-model",
      tool_protocol: "auto"
    }
  }
};

beforeEach(() => {
  vi.clearAllMocks();
  api.fetchAgentCoomiConfig.mockResolvedValue({
    data: {
      configPath: "C:/isolated/providers.json",
      content: `${JSON.stringify(initialConfig)}\n`,
      updatedAt: "2026-07-21T00:00:00Z"
    }
  });
  api.fetchAgentCoomiModels.mockResolvedValue({ data: { endpoint: "https://example.test/v1/models", models: [] } });
  api.updateAgentCoomiConfig.mockImplementation(async ({ content }: { content: string }) => ({
    data: {
      configPath: "C:/isolated/providers.json",
      content,
      updatedAt: "2026-07-21T00:00:01Z"
    }
  }));
  agentStore.refreshCoomiStatus.mockResolvedValue(undefined);
});

describe("CoomiConfigPanel", () => {
  it("renders free-form model comboboxes and only the Save and Apply footer actions", async () => {
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    expect(wrapper.find("input.coomi-model-input").exists()).toBe(true);
    expect(wrapper.find("input.coomi-fast-model-input").exists()).toBe(true);
    expect(wrapper.findAll("datalist")).toHaveLength(0);
    expect(wrapper.findAll(".llm-model-combobox")).toHaveLength(2);
    expect(wrapper.text()).not.toContain("设为当前");
    expect(wrapper.text()).not.toContain("测试响应");
    expect(wrapper.findAll(".coomi-config-footer .coomi-config-action").map((button) => button.text())).toEqual([
      "save保存",
      "task_alt应用"
    ]);
  });

  it("keeps custom model names and renders fetched suggestions in a scrollable custom list", async () => {
    api.fetchAgentCoomiModels.mockResolvedValue({
      data: { endpoint: "https://primary.example/v1/models", models: ["listed-model", "listed-fast-model"] }
    });
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    const standardInput = wrapper.find("input.coomi-model-input");
    const fastInput = wrapper.find("input.coomi-fast-model-input");
    await standardInput.setValue("private/custom-model");
    await fastInput.setValue("private/custom-fast-model");
    await wrapper.find(".coomi-model-fetch-row button").trigger("click");
    await flushPromises();

    expect((standardInput.element as HTMLInputElement).value).toBe("private/custom-model");
    expect((fastInput.element as HTMLInputElement).value).toBe("private/custom-fast-model");
    const list = wrapper.find(".coomi-standard-model-options");
    expect(list.exists()).toBe(true);
    expect(list.classes()).toContain("llm-options-menu--models");
    expect(list.findAll(".llm-model-option").map((option) => option.text())).toEqual([
      "listed-model",
      "listed-fast-model"
    ]);
  });

  it("creates an Anthropic preset with a key link and uses native model discovery", async () => {
    api.fetchAgentCoomiModels.mockResolvedValue({
      data: { endpoint: "https://api.anthropic.com/v1/models", models: ["claude-custom"] }
    });
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    await wrapper.find(".coomi-provider-create-trigger").trigger("click");
    expect(wrapper.find(".llm-provider-preset-option__icon").exists()).toBe(false);
    const anthropicPreset = wrapper
      .findAll(".llm-provider-preset-option")
      .find((option) => option.find(".llm-provider-preset-option__name").text() === "Anthropic");
    expect(anthropicPreset).toBeDefined();
    await anthropicPreset!.trigger("click");

    expect((wrapper.find('input[placeholder="deepseek"]').element as HTMLInputElement).value).toBe("anthropic");
    expect((wrapper.find('input[placeholder="https://api.example.com/v1"]').element as HTMLInputElement).value).toBe(
      "https://api.anthropic.com"
    );
    expect(wrapper.find(".coomi-provider-type-trigger").text()).toContain("Anthropic Messages");

    const keyLink = wrapper.find(".coomi-api-key-link");
    expect(keyLink.attributes("href")).toBe("https://console.anthropic.com/settings/keys");
    expect(keyLink.attributes("target")).toBe("_blank");

    const keyInput = wrapper.find("#coomi-api-key");
    expect(keyInput.attributes("type")).toBe("password");
    expect(keyInput.attributes("placeholder")).toBe("sk-ant-...");
    await wrapper.find(".llm-input-action__button").trigger("click");
    expect(keyInput.attributes("type")).toBe("text");

    await keyInput.setValue("sk-ant-test");
    await wrapper.find("input.coomi-model-input").setValue("private/claude-model");
    await wrapper.find(".coomi-model-fetch-row button").trigger("click");
    await flushPromises();

    expect(api.fetchAgentCoomiModels).toHaveBeenCalledWith({
      baseUrl: "https://api.anthropic.com",
      apiKey: "sk-ant-test",
      providerType: "anthropic_messages"
    });
    expect((wrapper.find("input.coomi-model-input").element as HTMLInputElement).value).toBe(
      "private/claude-model"
    );
  });

  it("offers provider presets when the config is empty", async () => {
    api.fetchAgentCoomiConfig.mockResolvedValueOnce({
      data: {
        configPath: "C:/isolated/providers.json",
        content: '{"version":1,"active":"","providers":{}}\n',
        updatedAt: "2026-07-21T00:00:00Z"
      }
    });
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    const presetSelect = wrapper.find(".coomi-empty-provider-preset");
    expect(presetSelect.exists()).toBe(true);
    await presetSelect.setValue("deepseek");

    expect(wrapper.find(".coomi-provider-picker").exists()).toBe(true);
    expect((wrapper.find('input[placeholder="https://api.example.com/v1"]').element as HTMLInputElement).value).toBe(
      "https://api.deepseek.com/v1"
    );
    expect(wrapper.find(".coomi-api-key-link").attributes("href")).toBe("https://platform.deepseek.com/api_keys");
  });

  it("normalizes legacy provider aliases to Coomi 1.2.1 canonical modes", async () => {
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    const typeTrigger = wrapper.find(".coomi-provider-type-trigger");
    expect(typeTrigger.text()).toContain("OpenAI Responses");
    await wrapper.findAll(".coomi-config-footer .coomi-config-action")[0].trigger("click");
    await flushPromises();

    const savedPayload = JSON.parse(api.updateAgentCoomiConfig.mock.calls[0][0].content);
    expect(savedPayload.providers.primary.type).toBe("openai_responses");
    expect(savedPayload.providers.secondary.type).toBe("openai_compatible");
  });

  it("loads existing token limits, saves edits and clears them back to provider defaults", async () => {
    api.fetchAgentCoomiConfig.mockResolvedValueOnce({ data: { content: JSON.stringify({
      ...initialConfig, providers: {
        ...initialConfig.providers,
        primary: { ...initialConfig.providers.primary, context_window: 98304, max_output_tokens: 8192 },
        secondary: { ...initialConfig.providers.secondary, context_window: 128000, max_output_tokens: 16384 }
      }
    }) } });
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();
    const context = wrapper.get<HTMLSelectElement>("#coomi-context-window");
    const output = wrapper.get<HTMLInputElement>("#coomi-max-output-tokens");
    const actions = wrapper.findAll(".coomi-config-action");
    expect(context.element.value).toBe("custom");
    expect(wrapper.get<HTMLInputElement>(".coomi-context-custom-input").element.value).toBe("98304");
    expect(output.element.value).toBe("8192");
    await context.setValue("256000");
    await output.setValue("32768");
    await actions[0].trigger("click");
    await flushPromises();
    const saved = JSON.parse(api.updateAgentCoomiConfig.mock.calls[0][0].content);
    expect(saved.providers.primary).toMatchObject({ context_window: 256000, max_output_tokens: 32768 });
    expect(saved.providers.secondary).toMatchObject({ context_window: 128000, max_output_tokens: 16384 });
    expect(context.element.value).toBe("256000");
    expect(output.element.value).toBe("32768");
    await context.setValue("");
    await output.setValue("");
    await actions[1].trigger("click");
    await flushPromises();
    const cleared = JSON.parse(api.updateAgentCoomiConfig.mock.calls[1][0].content);
    expect(cleared.providers.primary).not.toHaveProperty("context_window");
    expect(cleared.providers.primary).not.toHaveProperty("max_output_tokens");
    expect(context.element.value).toBe("");
    expect(output.element.value).toBe("");
  });

  it("creates a provider with an independent optional output cap", async () => {
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();
    await wrapper.get(".coomi-provider-create-trigger").trigger("click");
    await wrapper.get(".coomi-provider-custom-option").trigger("click");
    expect(wrapper.get<HTMLSelectElement>("#coomi-context-window").element.value).toBe("");
    const output = wrapper.get<HTMLInputElement>("#coomi-max-output-tokens");
    expect(output.element.value).toBe("");
    await output.setValue("4096");
    await wrapper.findAll(".coomi-config-action")[1].trigger("click");
    await flushPromises();
    const saved = JSON.parse(api.updateAgentCoomiConfig.mock.calls[0][0].content);
    expect(saved.active).toBe("new-provider");
    expect(saved.providers["new-provider"].max_output_tokens).toBe(4096);
    expect(saved.providers["new-provider"]).not.toHaveProperty("context_window");
    expect(saved.providers.primary).not.toHaveProperty("max_output_tokens");
  });

  it("validates integer token limits across providers before saving or applying", async () => {
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();
    await wrapper.get("#coomi-context-window").setValue("custom");
    const context = wrapper.get(".coomi-context-custom-input");
    const output = wrapper.get("#coomi-max-output-tokens");
    const actions = wrapper.findAll(".coomi-config-action");
    await context.setValue("1000abc");
    await actions[0].trigger("click");
    expect(wrapper.get(".llm-cfg__error").text()).toContain("上下文窗口必须是正整数");
    await context.setValue("1000");
    for (const value of ["0", "-1", "1.5", "1e2", "9007199254740992"]) {
      await output.setValue(value);
      await actions[1].trigger("click");
      expect(wrapper.get(".llm-cfg__error").text()).toContain("最大输出必须是正整数");
    }
    await output.setValue("1000");
    await wrapper.get(".coomi-provider-picker select").setValue("secondary");
    await actions[0].trigger("click");
    expect(wrapper.get(".llm-cfg__error").text()).toContain("primary：最大输出必须小于上下文窗口");
    expect(api.updateAgentCoomiConfig).not.toHaveBeenCalled();
    await wrapper.get(".coomi-provider-picker select").setValue("primary");
    await output.setValue("999");
    await actions[0].trigger("click");
    await flushPromises();
    const saved = JSON.parse(api.updateAgentCoomiConfig.mock.calls[0][0].content);
    expect(saved.providers.primary).toMatchObject({ context_window: 1000, max_output_tokens: 999 });
  });

  it("keeps existing legacy limits when saving credentials or applying another provider", async () => {
    api.fetchAgentCoomiConfig.mockResolvedValueOnce({ data: { content: JSON.stringify({
      ...initialConfig, providers: {
        primary: { ...initialConfig.providers.primary, context_window: 0, max_output_tokens: 0 },
        secondary: { ...initialConfig.providers.secondary, context_window: 4096, max_output_tokens: 8192 }
      }
    }) } });
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();
    const actions = wrapper.findAll(".coomi-config-action");
    await wrapper.get("#coomi-api-key").setValue("fixture-update");
    await actions[0].trigger("click");
    await flushPromises();
    expect(api.updateAgentCoomiConfig.mock.calls.length).toBe(1);
    const saved = JSON.parse(api.updateAgentCoomiConfig.mock.calls[0][0].content);
    expect(saved.providers.primary.api_key === "fixture-update").toBe(true);
    expect(saved.providers.primary.context_window).toBe(0);
    expect(saved.providers.primary.max_output_tokens).toBe(0);
    await wrapper.get(".coomi-provider-picker select").setValue("secondary");
    await actions[1].trigger("click");
    await flushPromises();
    expect(api.updateAgentCoomiConfig.mock.calls.length).toBe(2);
    const applied = JSON.parse(api.updateAgentCoomiConfig.mock.calls[1][0].content);
    expect(applied.active).toBe("secondary");
    expect(applied.providers.secondary.max_output_tokens).toBe(8192);
    await wrapper.get("#coomi-max-output-tokens").setValue("4096");
    await actions[0].trigger("click");
    expect(wrapper.get(".llm-cfg__error").text()).toContain("最大输出必须小于上下文窗口");
    expect(api.updateAgentCoomiConfig.mock.calls.length).toBe(2);
  });

  it("omits the current provider type from the open menu instead of repeating its label", async () => {
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    const trigger = wrapper.find(".coomi-provider-type-trigger");
    expect(trigger.text()).toContain("OpenAI Responses");
    await trigger.trigger("click");

    const options = wrapper.findAll(".llm-provider-type-option");
    expect(options).toHaveLength(2);
    expect(options.map((option) => option.text())).toEqual(["OpenAI Compatible", "Anthropic Messages"]);
    expect(wrapper.find(".llm-options-menu--provider").text()).not.toContain("OpenAI Responses");

    await options[0].trigger("click");
    expect(wrapper.find(".coomi-provider-type-trigger").text()).toContain("OpenAI Compatible");
    expect(wrapper.find(".llm-options-menu--provider").exists()).toBe(false);
  });

  it("supports keyboard selection in the fetched model list", async () => {
    api.fetchAgentCoomiModels.mockResolvedValue({
      data: { endpoint: "https://primary.example/v1/models", models: ["model-a", "model-b", "model-c"] }
    });
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    await wrapper.find(".coomi-model-fetch-row button").trigger("click");
    await flushPromises();
    const standardInput = wrapper.find("input.coomi-model-input");
    expect(standardInput.attributes("aria-expanded")).toBe("true");

    await standardInput.trigger("keydown", { key: "ArrowDown" });
    await standardInput.trigger("keydown", { key: "Enter" });
    expect((standardInput.element as HTMLInputElement).value).toBe("model-b");
    expect(standardInput.attributes("aria-expanded")).toBe("false");
  });

  it("shows the provider type explanation from a compact hoverable and clickable info icon", async () => {
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    const help = wrapper.find(".llm-field-help");
    const trigger = wrapper.find(".llm-field-help__trigger");
    expect(trigger.text()).toBe("!");
    expect(trigger.attributes("aria-expanded")).toBe("false");
    expect(wrapper.find(".llm-field-help__tooltip").exists()).toBe(false);

    await help.trigger("mouseenter");
    expect(wrapper.find(".llm-field-help__tooltip").exists()).toBe(true);
    await help.trigger("mouseleave");
    expect(wrapper.find(".llm-field-help__tooltip").exists()).toBe(false);

    await trigger.trigger("click");
    expect(trigger.attributes("aria-expanded")).toBe("true");
    expect(wrapper.find(".llm-field-help__tooltip").text()).toContain("Coomi 1.2.1");
    await trigger.trigger("keydown", { key: "Escape" });
    expect(wrapper.find(".llm-field-help__tooltip").exists()).toBe(false);
  });

  it("saves without changing active and applies the edited provider after an id rename", async () => {
    const wrapper = shallowMount(CoomiConfigPanel, { props: { visible: true } });
    await flushPromises();

    const providerSelect = wrapper.find(".coomi-provider-picker select");
    await providerSelect.setValue("secondary");
    await wrapper.find('input[placeholder="deepseek"]').setValue("renamed-secondary");

    const footerActions = wrapper.findAll(".coomi-config-footer .coomi-config-action");
    await footerActions[0].trigger("click");
    await flushPromises();
    const savedPayload = JSON.parse(api.updateAgentCoomiConfig.mock.calls[0][0].content);
    expect(savedPayload.active).toBe("primary");
    expect(savedPayload.providers["renamed-secondary"].model).toBe("secondary-model");
    expect(savedPayload.providers.secondary).toBeUndefined();
    expect(agentStore.refreshCoomiStatus).not.toHaveBeenCalled();

    await footerActions[1].trigger("click");
    await flushPromises();
    const appliedPayload = JSON.parse(api.updateAgentCoomiConfig.mock.calls[1][0].content);
    expect(appliedPayload.active).toBe("renamed-secondary");
    expect(agentStore.refreshCoomiStatus).toHaveBeenCalledTimes(1);
    expect(wrapper.emitted("saved")).toHaveLength(1);
  });
});
