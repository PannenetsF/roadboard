import { App, Platform, Plugin, PluginSettingTab, Setting } from "obsidian";
import { RoadboardClient } from "./src/socket-client";
import { RoadboardState, RoadboardSettings, DEFAULT_SETTINGS, defaultSocketPath } from "./src/state";
import { BOARD_VIEW, BoardView } from "./src/board-view";
import { registerIcons } from "./src/icons";

export default class RoadboardPlugin extends Plugin {
  settings: RoadboardSettings = DEFAULT_SETTINGS;
  client!: RoadboardClient;
  state!: RoadboardState;

  async onload(): Promise<void> {
    registerIcons();
    await this.loadSettings();

    const path = this.settings.socketPath || defaultSocketPath();
    this.client = new RoadboardClient(path, this.settings.autoReconnect);
    this.state = new RoadboardState(this.client);
    this.client.start();

    this.registerView(BOARD_VIEW, (leaf) => new BoardView(leaf, this));

    this.addRibbonIcon("roadboard", "Open roadboard", () => this.openBoard());
    this.addCommand({
      id: "open-board",
      name: "Open roadmap board",
      callback: () => this.openBoard(),
    });

    this.addSettingTab(new RoadboardSettingTab(this.app, this));
  }

  async onunload(): Promise<void> {
    this.client.stop();
  }

  private async openBoard(): Promise<void> {
    const { workspace } = this.app;
    const existing = workspace.getLeavesOfType(BOARD_VIEW)[0];
    if (existing) {
      workspace.revealLeaf(existing);
      return;
    }
    const leaf = Platform.isMobileApp
      ? workspace.getLeaf(true)
      : workspace.getRightLeaf(true);
    if (leaf) {
      await leaf.setViewState({ type: BOARD_VIEW, active: true });
      workspace.revealLeaf(leaf);
    }
  }

  async loadSettings(): Promise<void> {
    const raw = await this.loadData();
    this.settings = { ...DEFAULT_SETTINGS, ...(raw ?? {}) };
  }

  async saveSettings(): Promise<void> {
    await this.saveData(this.settings);
  }
}

class RoadboardSettingTab extends PluginSettingTab {
  constructor(app: App, private plugin: RoadboardPlugin) {
    super(app, plugin);
  }

  display(): void {
    const { containerEl } = this;
    containerEl.empty();
    containerEl.createEl("h2", { text: "Roadboard" });

    new Setting(containerEl)
      .setName("Daemon socket path")
      .setDesc("Override the roadboard unix socket. Leave blank for the XDG default.")
      .addText((tc) =>
        tc
          .setPlaceholder(defaultSocketPath())
          .setValue(this.plugin.settings.socketPath)
          .onChange(async (v) => {
            this.plugin.settings.socketPath = v.trim();
            await this.plugin.saveSettings();
          })
      );

    new Setting(containerEl)
      .setName("Auto-reconnect")
      .setDesc("Retry connecting to the daemon with backoff.")
      .addToggle((tg) =>
        tg.setValue(this.plugin.settings.autoReconnect).onChange(async (v) => {
          this.plugin.settings.autoReconnect = v;
          await this.plugin.saveSettings();
        })
      );

    new Setting(containerEl)
      .setName("Apply and reconnect")
      .addButton((b) =>
        b.setButtonText("Reconnect").onClick(() => {
          this.plugin.client.restart(
            this.plugin.settings.socketPath || defaultSocketPath()
          );
        })
      );
  }
}
