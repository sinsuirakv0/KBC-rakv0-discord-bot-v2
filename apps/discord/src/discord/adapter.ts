import {
  Client,
  ChannelType,
  Events,
  GatewayIntentBits,
  MessageFlags,
  Partials,
  type Interaction,
  type Message,
  type MessageComponentInteraction,
  type MessageReaction,
  type PartialMessage,
  type ModalSubmitInteraction,
  type PartialMessageReaction,
  type PartialUser,
  type User,
} from "discord.js";
import type { Server } from "node:http";

import type { DiscordAdapterConfig } from "../config";
import { createEventUpdateServer } from "../external-events/server";
import { createCore, type NativeCore } from "../protocol/native";
import type { ActionOutcome, CoreAction, CoreEvent } from "../protocol";
import { CoreActionDispatcher } from "./action-dispatcher";
import { createActionFailure, executeCoreAction } from "./actions";
import {
  CoreEventDispatcher,
  type EventDispatcherMetrics,
} from "./event-dispatcher";
import {
  createActionResultEvent,
  createComponentInteractionEvent,
  createDiscordReadyEvent,
  createMessageCreateEvent,
  createModalSubmitEvent,
  createReactionAddEvent,
  createReactionClearEvent,
  createReactionRemoveEvent,
} from "./events";
import { InteractionRegistry } from "./interaction-registry";

const EVENT_BUFFER_CAPACITY = 64;
const ACTION_CONCURRENCY = 3;
const ACTION_DISPATCH_CAPACITY = 16;

export interface DiscordAdapterCallbacks {
  onReady(userTag: string): void;
  onActionError(actionId: string, error: unknown): void;
  onNotificationError(error: unknown): void;
  onFatalError(error: unknown): void;
  onEventDispatcherMetrics?(metrics: EventDispatcherMetrics): void;
}

export class DiscordAdapter {
  private readonly eventDispatcher: CoreEventDispatcher;
  private readonly actionDispatcher: CoreActionDispatcher;
  private readonly interactionRegistry = new InteractionRegistry();
  private actionLoop: Promise<void> | undefined;
  private shutdownPromise: Promise<void> | undefined;
  private notificationServer: Server | undefined;
  private notificationRetry: NodeJS.Timeout | undefined;
  private notificationsReady = false;
  private isStarted = false;
  private isStopping = false;

  private constructor(
    private readonly config: DiscordAdapterConfig,
    private readonly core: NativeCore,
    private readonly client: Client,
    private readonly callbacks: DiscordAdapterCallbacks,
  ) {
    this.eventDispatcher = new CoreEventDispatcher(
      core,
      EVENT_BUFFER_CAPACITY,
      (metrics) => this.callbacks.onEventDispatcherMetrics?.(metrics),
    );
    this.actionDispatcher = new CoreActionDispatcher(
      (action) => this.executeAction(action),
      (error) => this.fail(error),
      ACTION_CONCURRENCY,
      ACTION_DISPATCH_CAPACITY,
    );
  }

  public static async create(
    config: DiscordAdapterConfig,
    callbacks: DiscordAdapterCallbacks,
  ): Promise<DiscordAdapter> {
    const core = await createCore({
      ffmpegPath: config.ffmpegPath,
      ...(config.githubData
        ? {
            githubDataOwner: config.githubData.owner,
            githubDataRepository: config.githubData.repository,
            githubDataBranch: config.githubData.branch,
            githubDataToken: config.githubData.token,
          }
        : {}),
      ...(config.northflank
        ? {
            northflankApiToken: config.northflank.token,
            northflankProjectId: config.northflank.projectId,
            northflankServiceId: config.northflank.serviceId,
            northflankContainerName: config.northflank.containerName,
            botUptimeStartedAt: config.northflank.uptimeStartedAt,
          }
        : {}),
      nodeVersion: process.version,
    });
    const client = new Client({
      intents: [
        GatewayIntentBits.Guilds,
        GatewayIntentBits.GuildMembers,
        GatewayIntentBits.GuildMessages,
        GatewayIntentBits.DirectMessages,
        GatewayIntentBits.MessageContent,
        GatewayIntentBits.GuildMessageReactions,
      ],
      partials: [Partials.Channel, Partials.Message, Partials.Reaction, Partials.User],
    });

    return new DiscordAdapter(config, core, client, callbacks);
  }

  public async start(): Promise<void> {
    if (this.isStarted) {
      throw new Error("Discord adapter is already started.");
    }

    this.isStarted = true;
    this.client.once(Events.ClientReady, this.handleReady);
    this.client.on(Events.MessageCreate, this.handleMessageCreate);
    this.client.on(Events.MessageReactionAdd, this.handleReactionAdd);
    this.client.on(Events.MessageReactionRemove, this.handleReactionRemove);
    this.client.on(Events.MessageReactionRemoveAll, this.handleReactionRemoveAll);
    this.client.on(Events.MessageReactionRemoveEmoji, this.handleReactionRemoveEmoji);
    this.client.on(Events.InteractionCreate, this.handleInteractionCreate);
    this.actionLoop = this.consumeActions().catch((error: unknown) => {
      this.fail(error);
    });

    try {
      await this.client.login(this.config.discordToken);
    } catch (error) {
      await this.shutdown();
      throw error;
    }
  }

  public shutdown(): Promise<void> {
    this.shutdownPromise ??= this.performShutdown();
    return this.shutdownPromise;
  }

  private readonly handleReady = (): void => {
    this.dispatchEvent(createDiscordReadyEvent());
    this.callbacks.onReady(this.client.user?.tag ?? "unknown");
    this.startEventUpdates();
    void this.prepareNotifications();
  };

  private startEventUpdates(): void {
    const config = this.config.eventUpdate ?? this.config.motionRender;
    if (!config || this.notificationServer) {
      return;
    }
    this.notificationServer = createEventUpdateServer({
      secret: this.config.eventUpdate?.secret,
      motionSecret: this.config.motionRender?.secret,
      core: this.core,
      isReady: () => this.client.isReady() && (!this.config.eventUpdate || this.notificationsReady),
      isMotionReady: () => this.client.isReady() && !this.isStopping,
    });
    this.notificationServer.on("error", (error: unknown) => this.fail(error));
    this.notificationServer.listen(config.port, config.host);
  }

  private async prepareNotifications(): Promise<void> {
    try {
      await this.core.prepareNotifications();
      this.notificationsReady = true;
    } catch (error) {
      this.notificationsReady = false;
      this.callbacks.onNotificationError(error);
      if (!this.isStopping) {
        this.notificationRetry = setTimeout(
          () => void this.prepareNotifications(),
          30_000,
        );
        this.notificationRetry.unref();
      }
    }
  }

  private readonly handleMessageCreate = (message: Message): void => {
    if (message.author.bot || this.isStopping) {
      return;
    }
    // DMでは専用キー発行のコマンドだけを受け付ける。通常のコマンドは引き続きサーバー内限定。
    if (!message.guildId && (message.channel.type !== ChannelType.DM ||
        !/^o\.abyssborder\s+key$/i.test(message.content.trim()))) {
      return;
    }
    this.dispatchEvent(createMessageCreateEvent(message));
  };

  private readonly handleReactionAdd = (
    reaction: MessageReaction | PartialMessageReaction,
    user: User | PartialUser,
  ): void => {
    if (user.id === this.client.user?.id || user.bot || this.isStopping) {
      return;
    }
    this.dispatchEvent(createReactionAddEvent(reaction, user));
  };

  private readonly handleReactionRemove = (
    reaction: MessageReaction | PartialMessageReaction,
    user: User | PartialUser,
  ): void => {
    if (user.id === this.client.user?.id || user.bot || this.isStopping) {
      return;
    }
    this.dispatchEvent(createReactionRemoveEvent(reaction, user));
  };

  private readonly handleReactionRemoveAll = (message: Message | PartialMessage): void => {
    if (this.isStopping) return;
    const event = createReactionClearEvent(message, null);
    if (event) this.dispatchEvent(event);
  };

  private readonly handleReactionRemoveEmoji = (
    reaction: MessageReaction | PartialMessageReaction,
  ): void => {
    if (this.isStopping || reaction.emoji.id || !reaction.emoji.name) return;
    const event = createReactionClearEvent(reaction.message, reaction.emoji.name);
    if (event) this.dispatchEvent(event);
  };

  private readonly handleInteractionCreate = (interaction: Interaction): void => {
    if (
      this.isStopping
      || !(interaction.isMessageComponent() || interaction.isModalSubmit())
      || !isCoreInteraction(interaction.customId)
    ) {
      return;
    }
    if (interaction.customId.startsWith("botstatus:")) {
      if (!interaction.isMessageComponent()) {
        return;
      }
      const ownerId = botStatusOwnerId(interaction.customId);
      if (ownerId !== interaction.user.id) {
        void interaction.reply({
          content: "このステータス画面はコマンド実行者専用です。",
          flags: MessageFlags.Ephemeral,
        }).catch((error: unknown) => this.fail(error));
        return;
      }
      void this.handleDeferredComponent(interaction);
      return;
    }
    if (interaction.isModalSubmit()) {
      void this.handleModalSubmit(interaction);
      return;
    }
    if (shouldDeferComponent(interaction.customId)) {
      void this.handleDeferredComponent(interaction);
      return;
    }
    if (!this.interactionRegistry.register(interaction)) {
      void interaction.reply({
        content: "設定処理が混み合っています。時間をおいて再度お試しください。",
        flags: MessageFlags.Ephemeral,
      }).catch((error: unknown) => this.fail(error));
      return;
    }
    this.dispatchInteraction(
      createComponentInteractionEvent(interaction),
      interaction.id,
    );
  };

  private async handleDeferredComponent(
    interaction: MessageComponentInteraction,
  ): Promise<void> {
    try {
      await interaction.deferUpdate();
      if (!this.interactionRegistry.register(interaction)) {
        await interaction.editReply({
          content: "設定処理が混み合っています。時間をおいて再度お試しください。",
          components: [],
        });
        return;
      }
      this.dispatchInteraction(
        createComponentInteractionEvent(interaction),
        interaction.id,
      );
    } catch (error) {
      this.fail(error);
    }
  }

  private async handleModalSubmit(
    interaction: ModalSubmitInteraction,
  ): Promise<void> {
    try {
      await interaction.deferReply({ flags: MessageFlags.Ephemeral });
      if (!this.interactionRegistry.register(interaction)) {
        await interaction.editReply(
          "設定処理が混み合っています。時間をおいて再度お試しください。",
        );
        return;
      }
      this.dispatchInteraction(createModalSubmitEvent(interaction), interaction.id);
    } catch (error) {
      this.fail(error);
    }
  }

  private dispatchEvent(event: CoreEvent): void {
    void this.eventDispatcher.submit(event).catch((error: unknown) => {
      this.fail(error);
    });
  }

  private dispatchInteraction(event: CoreEvent, interactionId: string): void {
    void this.eventDispatcher.submit(event).catch((error: unknown) => {
      this.interactionRegistry.remove(interactionId);
      this.fail(error);
    });
  }

  private async consumeActions(): Promise<void> {
    while (!this.isStopping) {
      if (!await this.actionDispatcher.waitForCapacity()) {
        return;
      }
      const action = await this.core.nextAction();
      if (!action || this.isStopping) {
        return;
      }
      if (!this.actionDispatcher.dispatch(action)) {
        return;
      }
    }
  }

  private async executeAction(action: CoreAction): Promise<void> {
    let outcome: ActionOutcome;
    try {
      outcome = await executeCoreAction(
        this.client,
        action.action,
        this.config.outgoingMessagePrefix,
        this.interactionRegistry,
      );
    } catch (error) {
      this.callbacks.onActionError(action.actionId, error);
      outcome = createActionFailure(error);
    }

    if (!this.isStopping) {
      await this.eventDispatcher.submit(createActionResultEvent(action, outcome));
    }
  }

  private fail(error: unknown): void {
    if (this.isStopping) {
      return;
    }

    this.callbacks.onFatalError(error);
    void this.shutdown().catch((shutdownError: unknown) => {
      this.callbacks.onFatalError(shutdownError);
    });
  }

  private async performShutdown(): Promise<void> {
    this.isStopping = true;
    this.notificationsReady = false;
    if (this.notificationRetry) {
      clearTimeout(this.notificationRetry);
      this.notificationRetry = undefined;
    }
    const serverClose = this.notificationServer
      ? closeServer(this.notificationServer)
      : Promise.resolve();
    this.client.off(Events.ClientReady, this.handleReady);
    this.client.off(Events.MessageCreate, this.handleMessageCreate);
    this.client.off(Events.MessageReactionAdd, this.handleReactionAdd);
    this.client.off(Events.MessageReactionRemove, this.handleReactionRemove);
    this.client.off(Events.MessageReactionRemoveAll, this.handleReactionRemoveAll);
    this.client.off(Events.MessageReactionRemoveEmoji, this.handleReactionRemoveEmoji);
    this.client.off(Events.InteractionCreate, this.handleInteractionCreate);
    this.client.destroy();
    this.actionDispatcher.close();
    this.eventDispatcher.close();

    let shutdownError: unknown;
    try {
      await this.core.shutdown();
    } catch (error) {
      shutdownError = error;
    }
    await serverClose;
    await this.actionLoop;
    await this.actionDispatcher.waitForIdle();

    if (shutdownError !== undefined) {
      throw shutdownError;
    }
  }
}

function shouldDeferComponent(customId: string): boolean {
  return customId === "settings:notification-category"
    || customId.startsWith("settings:notification-page:")
    || customId === "settings:roles"
    || customId === "settings:maintainers"
    || customId.startsWith("settings:maintainer-page:");
}

function isCoreInteraction(customId: string): boolean {
  return customId.startsWith("settings:") || customId.startsWith("botstatus:");
}

function botStatusOwnerId(customId: string): string | undefined {
  return /^botstatus:(\d{17,20}):/.exec(customId)?.[1];
}

function closeServer(server: Server): Promise<void> {
  return new Promise((resolve, reject) => {
    server.close((error) => (error ? reject(error) : resolve()));
  });
}
