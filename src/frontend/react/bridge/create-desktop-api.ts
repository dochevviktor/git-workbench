import type { z } from 'zod';
import { statisticsLimits } from '../../../common/ipc/statistics';
import type { DesktopApi, Unsubscribe } from '../../../common/ipc/api';
import { events, requests } from '../../../common/ipc/contracts';
import type { RequestContract } from '../../../common/ipc/contracts';
import { failure, resultSchema } from '../../../common/ipc/result';
import type { IpcResult } from '../../../common/ipc/result';

type TransportListener = (event: unknown, payload: unknown) => void;

export interface IpcTransport {
  invoke(channel: string, payload: unknown): Promise<unknown>;
  on(channel: string, listener: TransportListener): void;
  removeListener(channel: string, listener: TransportListener): void;
}

export function createDesktopApi(transport: IpcTransport, timeoutMs = 15_000): DesktopApi {
  const invoke = <Input, Output>(
    contract: RequestContract<Input, Output>,
    input: Input,
    deadlineMs = timeoutMs,
  ): Promise<IpcResult<Output>> => {
    const parsedInput = contract.input.safeParse(input);
    if (!parsedInput.success) {
      return Promise.resolve(failure('INVALID_REQUEST', 'The request is not valid.'));
    }

    return new Promise((resolve) => {
      const timer = setTimeout(
        () => resolve(failure('TIMEOUT', 'The application did not respond in time.')),
        deadlineMs,
      );

      // Also catch a synchronous transport failure (for example a destroyed renderer).
      void Promise.resolve()
        .then(() => transport.invoke(contract.channel, parsedInput.data))
        .then((response) => {
          const parsed = resultSchema(contract.output).safeParse(response);
          resolve(
            parsed.success
              ? parsed.data
              : failure('INTERNAL_ERROR', 'The application returned an invalid response.'),
          );
        })
        .catch(() => resolve(failure('UNAVAILABLE', 'The application connection is unavailable.')))
        .finally(() => clearTimeout(timer));
    });
  };

  const subscribe = <Payload>(
    contract: { channel: string; payload: z.ZodType<Payload> },
    listener: (payload: Payload) => void,
  ): Unsubscribe => {
    const wrapped: TransportListener = (_event, payload) => {
      const parsed = contract.payload.safeParse(payload);
      if (parsed.success) listener(parsed.data);
    };
    transport.on(contract.channel, wrapped);
    let subscribed = true;
    return () => {
      if (!subscribed) return;
      subscribed = false;
      // The same function reference must be passed to removeListener.
      transport.removeListener(contract.channel, wrapped);
    };
  };

  return {
    workspace: {
      list: () => invoke(requests.getWorkspaces, undefined),
      edit: (request) => invoke(requests.editWorkspace, request),
      open: (request) => invoke(requests.openWorkspace, request),
      onChanged: (listener) => subscribe(events.workspacesChanged, listener),
    },
    ai: {
      getSettings: () => invoke(requests.getAiSettings, undefined),
      listModels: (request) => invoke(requests.listAiModels, request, 15000),
      configure: (request) => {
        const parsed = requests.configureAi.input.safeParse(request);
        return parsed.success
          ? invoke(requests.configureAi, parsed.data, 310000)
          : Promise.resolve(failure('INVALID_REQUEST', 'The request is not valid.'));
      },
      disable: () => invoke(requests.disableAi, undefined),
      preview: (request) => invoke(requests.previewAi, request, 15000),
      send: (request) => invoke(requests.sendAi, request, 130000),
      cancel: (request) => invoke(requests.cancelAi, request),
    },
    customCommands: {
      list: () => invoke(requests.listCustomCommands, undefined),
      save: (request) => invoke(requests.saveCustomCommand, request),
      remove: (request) => invoke(requests.removeCustomCommand, request),
      import: () => invoke(requests.importCustomCommands, undefined, 310_000),
      export: (request) => invoke(requests.exportCustomCommand, request, 310_000),
      pickFile: () => invoke(requests.pickCustomCommandFile, undefined, 310_000),
      preview: (request) => invoke(requests.previewCustomCommand, request),
      run: (request) => invoke(requests.runCustomCommand, request),
    },
    settings: {
      getProductivity: () => invoke(requests.getProductivityPreferences, undefined),
      setProductivity: (request) => invoke(requests.setProductivityPreferences, request),
      getGitInstance: () => invoke(requests.getGitInstance, undefined),
      saveGitInstance: (request) => invoke(requests.saveGitInstance, request),
      pickGitInstance: () => invoke(requests.pickGitInstance, undefined, 310_000),
      onChanged: (listener) => subscribe(events.settingsChanged, listener),
      getGit: (request) => invoke(requests.getGitSettings, request),
      saveGit: (request) => invoke(requests.saveGitSettings, request),
      openIssue: (request) => invoke(requests.openIssue, request),
    },
    externalTools: {
      list: () => invoke(requests.listExternalTools, undefined),
      save: (request) => invoke(requests.saveExternalTool, request),
      remove: (request) => invoke(requests.removeExternalTool, request),
      pickExecutable: () => invoke(requests.pickExternalTool, undefined, 310_000),
      run: (request) => invoke(requests.runExternalTool, request),
    },
    hosting: {
      getNotifications: () => invoke(requests.getHostingNotifications, undefined),
      setNotifications: (request) => invoke(requests.setHostingNotifications, request),
      refreshNotifications: (request) => invoke(requests.refreshHostingNotifications, request),
      openNotification: (request) => invoke(requests.openHostingNotification, request),
      manageCredential: (request) => invoke(requests.manageHostingCredential, request),
      onNotificationsChanged: (listener) => subscribe(events.hostingNotificationsChanged, listener),
      listActivity: (request) => invoke(requests.listHostingActivity, request),
      openActivity: (request) => invoke(requests.openHostingActivity, request),
      listAccounts: () => invoke(requests.listHostingAccounts, undefined),
      // Direct token entry is write-only; validation, storage and provider requests stay in main.
      connect: (request) => invoke(requests.connectHostingAccount, request, 310_000),
      beginOAuth: (request) => invoke(requests.beginHostingOAuth, request),
      pollOAuth: () => invoke(requests.pollHostingOAuth, undefined, 30000),
      disconnect: (request) => invoke(requests.disconnectHostingAccount, request),
      useForGit: (request) => invoke(requests.useHostingAccountForGit, request),
      openTokenSettings: () => invoke(requests.openHostingTokenSettings, undefined),
      listRepositories: (request) => invoke(requests.listHostedRepositories, request),
      getCloneTarget: (request) => invoke(requests.getHostedCloneTarget, request),
      openRepository: (request) => invoke(requests.openHostedRepository, request),
      cancel: () => invoke(requests.cancelHostingRequests, undefined),
    },
    app: { getInfo: () => invoke(requests.getAppInfo, undefined) },
    window: {
      getState: () => invoke(requests.getWindowState, undefined),
      command: (command) => invoke(requests.windowCommand, command),
      onStateChanged: (listener) => subscribe(events.windowStateChanged, listener),
    },
    edit: { command: (command) => invoke(requests.editCommand, command) },
    clipboard: { writeText: (request) => invoke(requests.writeClipboardText, request) },
    repository: {
      openCommitDetails: (request) => invoke(requests.openRepositoryCommitDetails, request),
      getCommitDetailsContext: () => invoke(requests.getRepositoryCommitDetailsContext, undefined),
      openFileHistory: (request) => invoke(requests.openRepositoryFileHistory, request, 30_000),
      getFileHistoryContext: () => invoke(requests.getRepositoryFileHistoryContext, undefined),
      getFileHistory: (request) => invoke(requests.getRepositoryFileHistory, request, 30_000),
      cancelInvestigation: (request) => invoke(requests.cancelRepositoryInvestigation, request),
      saveRevisionFile: (request) => invoke(requests.saveRepositoryRevisionFile, request, 310_000),
      openBlame: (request) => invoke(requests.openRepositoryBlame, request, 30_000),
      getBlameContext: () => invoke(requests.getRepositoryBlameContext, undefined),
      getBlame: (request) => invoke(requests.getRepositoryBlame, request, 30_000),
      onActivated: (listener) => subscribe(events.repositoryActivated, listener),
      getGitInfo: () => invoke(requests.getGitInfo, undefined),
      setTrust: (request) => invoke(requests.setRepositoryTrust, request),
      pickDirectory: () => invoke(requests.pickRepositoryDirectory, undefined),
      listRecent: () => invoke(requests.listRecentRepositories, undefined),
      listOpen: () => invoke(requests.listOpenRepositories, undefined),
      open: (request) => invoke(requests.openRepository, request),
      initialize: (request) => invoke(requests.initializeRepository, request),
      clone: (request) => invoke(requests.cloneRepository, request),
      testConnection: (request) => invoke(requests.testRepositoryConnection, request),
      getAutomaticFetch: () => invoke(requests.getAutomaticFetchPreference, undefined),
      setAutomaticFetch: (request) => invoke(requests.setAutomaticFetchPreference, request),
      close: (request) => invoke(requests.closeRepository, request),
      getTabPreferences: () => invoke(requests.getRepositoryTabPreferences, undefined),
      setTabOrientation: (orientation) =>
        invoke(requests.setRepositoryTabOrientation, { tabOrientation: orientation }),
      selectTab: (request) => invoke(requests.selectRepositoryTab, request),
      setRepositoryListVisible: (request) => invoke(requests.setRepositoryListVisible, request),
      reorderTabs: (request) => invoke(requests.reorderRepositoryTabs, { ids: [...request.ids] }),
      removeRecent: (request) => invoke(requests.removeRecentRepository, request),
      listManager: () => invoke(requests.listRepositoryManager, undefined),
      startManagerScan: () => invoke(requests.startRepositoryManagerScan, undefined),
      getManagerScan: () => invoke(requests.getRepositoryManagerScan, undefined),
      cancelManagerScan: () => invoke(requests.cancelRepositoryManagerScan, undefined),
      editManager: (request) => invoke(requests.editRepositoryManager, request),
      getManagerOverview: (request) => invoke(requests.getRepositoryManagerOverview, request),
      getWorkspaceRecovery: () => invoke(requests.getWorkspaceRecovery, undefined),
      recoverTab: (request) => invoke(requests.recoverRepositoryTab, request),
      revealWorkspaceStorage: () => invoke(requests.revealWorkspaceStorage, undefined),
      onInvalidated: (listener) => subscribe(events.repositoryInvalidated, listener),
      addSourceDirectory: (request) => invoke(requests.addSourceDirectory, request),
      removeSourceDirectory: (request) => invoke(requests.removeSourceDirectory, request),
      rescanSourceDirectory: (request) => invoke(requests.rescanSourceDirectory, request),
      getHistory: (request) => invoke(requests.getRepositoryHistory, request, 30_000),
      getCommitChanges: (request) => invoke(requests.getRepositoryCommitChanges, request),
      // The shared contract validates opt-in raster payloads as well as text in both directions.
      getDiff: (request) => invoke(requests.getRepositoryDiff, request),
      cancelDiff: (request) => invoke(requests.cancelRepositoryDiff, request),
      previewDiscard: (request) => invoke(requests.previewRepositoryDiscard, request),
      getWorkingChanges: (request) => invoke(requests.getRepositoryWorkingChanges, request),
      getConflicts: (request) => invoke(requests.getRepositoryConflicts, request),
      resolveConflict: (request) => invoke(requests.resolveRepositoryConflict, request),
      startConflictResolution: (request) => invoke(requests.startRepositoryConflictResolution, request),
      applyWorkingChange: (request) => invoke(requests.applyRepositoryWorkingChange, request),
      getCommitContext: (request) => invoke(requests.getRepositoryCommitContext, request),
      commit: (request) => invoke(requests.commitRepositoryChanges, request),
      getAmendChanges: (request) => invoke(requests.getRepositoryAmendChanges, request),
      getReferenceContext: (request) => invoke(requests.getRepositoryReferenceContext, request),
      applyReferenceAction: (request) => invoke(requests.applyRepositoryReferenceAction, request),
      getWorktrees: (request) => invoke(requests.getRepositoryWorktrees, request),
      startWorktreeOperation: (request) => invoke(requests.startRepositoryWorktreeOperation, request),
      getBisect: (request) => invoke(requests.getRepositoryBisect, request),
      getSigningSettings: (request) => invoke(requests.getRepositorySigningSettings, request),
      getStatistics: (request) =>
        invoke(
          requests.getRepositoryStatistics,
          request,
          statisticsLimits(request.limitScale).timeoutMs + 10000,
        ),
      cancelStatistics: (request) => invoke(requests.cancelRepositoryStatistics, request),
      setSigningKey: (request) => invoke(requests.setRepositorySigningKey, request),
      verifySignature: (request) => invoke(requests.verifyRepositorySignature, request),
      startBisectOperation: (request) => invoke(requests.startRepositoryBisectOperation, request),
      getLean: (request) => invoke(requests.getRepositoryLean, request),
      startLean: (request) => invoke(requests.startRepositoryLean, request),
      getGitFlow: (request) => invoke(requests.getRepositoryGitFlow, request),
      startGitFlowOperation: (request) => invoke(requests.startRepositoryGitFlowOperation, request),
      getSubmodules: (request) => invoke(requests.getRepositorySubmodules, request),
      getSubmoduleComparison: (request) => invoke(requests.getRepositorySubmoduleComparison, request),
      startSubmoduleOperation: (request) => invoke(requests.startRepositorySubmoduleOperation, request),
      openSubmodule: (request) => invoke(requests.openRepositorySubmodule, request),
      startMergeRebase: (request) => invoke(requests.startRepositoryMergeRebase, request),
      getMergeRebasePreview: (request) => invoke(requests.getRepositoryMergeRebasePreview, request),
      getHistoryOperationPreview: (request) => invoke(requests.getRepositoryHistoryOperationPreview, request),
      startHistoryOperation: (request) => invoke(requests.startRepositoryHistoryOperation, request),
      getInteractiveRebasePlan: (request) => invoke(requests.getRepositoryInteractiveRebasePlan, request),
      startInteractiveRebase: (request) => invoke(requests.startRepositoryInteractiveRebase, request),
      listRemotes: (request) => invoke(requests.listRepositoryRemotes, request),
      applyRemoteAction: (request) => invoke(requests.applyRepositoryRemoteAction, request),
      startNetworkOperation: (request) => invoke(requests.startRepositoryNetworkOperation, request),
      previewPush: (request) => invoke(requests.previewRepositoryPush, request),
      previewLocalChanges: (request) => invoke(requests.previewRepositoryLocalChanges, request),
      getRecovery: (request) => invoke(requests.getRepositoryRecovery, request),
      recover: (request) => invoke(requests.recoverRepository, request),
      listStashes: (request) => invoke(requests.listRepositoryStashes, request),
      getStashDetails: (request) => invoke(requests.getRepositoryStashDetails, request),
      startStashOperation: (request) => invoke(requests.startRepositoryStashOperation, request),
      savePatch: (request) => invoke(requests.saveRepositoryPatch, request, 310_000),
      copyPatch: (request) => invoke(requests.copyRepositoryPatch, request),
      previewPatch: (request) => invoke(requests.previewRepositoryPatch, request, 310_000),
      applyPatch: (request) => invoke(requests.applyRepositoryPatch, request),
      releasePatch: (request) => invoke(requests.releaseRepositoryPatch, request),
      openPullRequest: (request) => invoke(requests.openRepositoryPullRequest, request),
      listOperations: () => invoke(requests.listRepositoryOperations, undefined),
      cancelOperation: (request) => invoke(requests.cancelRepositoryOperation, request),
      onOperationChanged: (listener) => subscribe(events.repositoryOperationChanged, listener),
      // The shared contract validates the optional directory cursor and the returned continuation.
      getRevisionTree: (request) => invoke(requests.getRepositoryRevisionTree, request),
      getRevisionBlob: (request) => invoke(requests.getRepositoryRevisionBlob, request),
      getLfsFile: (request) => invoke(requests.getRepositoryLfsFile, request),
      getLfsContext: (request) => invoke(requests.getRepositoryLfsContext, request),
      startLfsOperation: (request) => invoke(requests.startRepositoryLfsOperation, request),
      startLfsInitialization: (request) => invoke(requests.startRepositoryLfsInitialization, request),
      saveLfsPayload: (request) => invoke(requests.saveRepositoryLfsPayload, request),
      openInFileManager: (location) => invoke(requests.openRepositoryInFileManager, location),
    },
  };
}
