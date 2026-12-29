<script lang="ts">
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { untrack } from 'svelte';
  import { onDestroy } from 'svelte';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import PipelineBadge from '#lib/components/PipelineBadge.svelte';
  import Modal from '#lib/components/Modal.svelte';
  import { artifacts, connectJobLogWebSocket, pipelines, repos } from '#lib/api/client.svelte';
  import type { CiArtifact } from '#lib/api/artifacts';
  import type { PipelineSummary, WorkflowDispatchInput, WorkflowNote } from '#lib/api/pipelines';
  import {
    LatestRepositoryRequestFence,
    LatestRepositoryResourceRequestFence,
    type RepositoryResourceRequestClaim,
  } from '#lib/asyncStateOwnership';
  import { createT, formatDate } from '#lib/i18n';
  import { linkedId } from '#lib/htmlUrlTargets';
  import { viewerPermission } from '#lib/viewerPermission.svelte';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import { createConfirmer } from '#lib/confirm.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import Pagination from '#lib/components/Pagination.svelte';
  import { leftForLastPage, listHref, pageNumber } from '#lib/utils/listAddress';
  import { parseServerTime } from '#lib/serverTime';
  import { personGate, type PersonGate } from '#lib/pipelineGate';
  import { stepOutput } from '#lib/stepOutput';
  import { hostOf, isHttpUrl } from '#lib/utils/url';

  const t = createT();
  const confirmer = createConfirmer();

  let owner = $derived(page.params.owner!);
  let repo = $derived(page.params.repo!);
  // Running, retrying, cancelling and deleting an artifact are `RepoWrite`. Who
  // may play or approve a job that waits is in the job's `gate`.
  const permission = viewerPermission(() => owner, () => repo);
  const canWrite = $derived(permission.canWrite);
  let pipelineList = $state<PipelineSummary[]>([]);
  let currentPage = $derived(pageNumber(page.url));
  let totalPages = $state<number | null>(null);
  let selectedPipeline = $state<any>(null);
  let selectedPipelineId = $state<number | null>(null);
  let loading = $state(true);
  let error = $state('');
  // Why the list, or the pipeline that is open, could not be read. The next
  // answer takes it back.
  let listError = $state('');
  let detailError = $state('');
  let selectedJob = $state<any>(null);
  let showLogPanel = $state(false);
  let logContent = $state('');
  // A job of steps lists them above its log; picking one shows that step's own
  // log instead of the whole job's.
  let selectedStep = $state<number | null>(null);
  let stepLog = $state('');
  let stepLogError = $state('');
  // When the logs of the job were deleted for their age, if they were.
  let logRemovedAt = $state<string | null>(null);
  // A step has a log of its own once it has ended; until then, and when its job
  // was canceled, the job's log is what shows its output.
  let shownLog = $derived(selectedStep === null ? logContent : stepLogError || stepLog || stepOutput(logContent, selectedStep));
  const selectedJobSteps = $derived<any[]>(
    (selectedPipeline?.stages ?? [])
      .flatMap((stage: any) => stage.jobs || [])
      .find((job: any) => job.id === selectedJob?.id)?.steps ?? [],
  );
  let logStreamStatus = $state<'idle' | 'connected' | 'closed' | 'error'>('idle');
  let logStreamError = $state('');
  let logContentEl = $state<HTMLPreElement | null>(null);
  let logSocket: WebSocket | null = null;
  let logOffset = 0;
  // The server wrote the job's log whole again (the final log after a live
  // one): the next read starts over instead of appending at the old offset.
  let logResetPending = false;
  let logSyncingClaim: RepositoryResourceRequestClaim<string> | null = null;
  let logSyncRequestedClaim: RepositoryResourceRequestClaim<string> | null = null;
  let activeLogClaim: RepositoryResourceRequestClaim<string> | null = null;
  let artifactList = $state<CiArtifact[]>([]);
  let artifactsLoading = $state(false);
  let artifactsError = $state('');
  let downloadingArtifactId = $state<number | null>(null);
  let deletingArtifactId = $state<number | null>(null);
  let triggerBranches = $state<Array<{ name: string; is_default: boolean }>>([]);
  let triggerRef = $state('');
  let triggerSchemaRef = $state('');
  let triggerInputDefinitions = $state<WorkflowDispatchInput[]>([]);
  let triggerInputs = $state<Record<string, string>>({});
  let triggerNotes = $state<WorkflowNote[]>([]);
  let triggerSchemaLoading = $state(false);
  let triggering = $state(false);
  let busyPipelineIds = $state<Set<number>>(new Set());
  let busyJobIds = $state<Set<number>>(new Set());
  const pipelineListRequests = new LatestRepositoryRequestFence();
  const pipelineDetailRequests = new LatestRepositoryResourceRequestFence<number>();
  const artifactRequests = new LatestRepositoryResourceRequestFence<number>();
  const triggerRefRequests = new LatestRepositoryRequestFence();
  const triggerSchemaRequests = new LatestRepositoryResourceRequestFence<string>();
  const jobRequests = new LatestRepositoryResourceRequestFence<string>();
  let routeGeneration = 0;
  let selectionGeneration = 0;

  // Auto-refresh for running pipelines
  let refreshInterval: ReturnType<typeof setInterval> | null = null;

  function normalizePipelineDetail(detail: any) {
    if (!detail?.pipeline) return detail;
    return {
      ...detail.pipeline,
      ref: detail.pipeline.ref_name,
      stages: (detail.stages || []).map((entry: any) => ({ ...entry.stage, jobs: entry.jobs || [] })),
    };
  }

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    routeGeneration += 1;
    selectionGeneration += 1;
    pipelineDetailRequests.begin(expectedOwner, expectedRepo, 0);
    artifactRequests.begin(expectedOwner, expectedRepo, 0);
    triggerSchemaRequests.begin(expectedOwner, expectedRepo, '');
    jobRequests.begin(expectedOwner, expectedRepo, '');
    if (refreshInterval) {
      clearInterval(refreshInterval);
      refreshInterval = null;
    }
    disconnectJobLogSocket();
    pipelineList = [];
    totalPages = null;
    selectedPipeline = null;
    selectedPipelineId = null;
    selectedJob = null;
    showLogPanel = false;
    logContent = '';
    logOffset = 0;
    activeLogClaim = null;
    artifactList = [];
    artifactsLoading = false;
    artifactsError = '';
    downloadingArtifactId = null;
    deletingArtifactId = null;
    triggerBranches = [];
    triggerRef = '';
    triggerSchemaRef = '';
    triggerInputDefinitions = [];
    triggerNotes = [];
    triggerInputs = {};
    triggerSchemaLoading = false;
    triggering = false;
    busyPipelineIds = new Set();
    busyJobIds = new Set();
    loading = true;
    error = '';
    listError = '';
    detailError = '';
    void loadTriggerRefs(expectedOwner, expectedRepo);
    return () => { if (refreshInterval) clearInterval(refreshInterval); };
  });

  $effect(() => {
    const expected = [owner, repo, currentPage] as const;
    untrack(() => void loadPipelines(...expected));
  });

  $effect(() => {
    // Start auto-refresh when a pipeline is running
    if (selectedPipeline?.status === 'running' || selectedPipeline?.status === 'pending') {
      if (!refreshInterval) {
        refreshInterval = setInterval(() => {
          if (selectedPipeline) {
            const refreshingId = selectedPipeline.id;
            const expectedOwner = owner;
            const expectedRepo = repo;
            const expectedRoute = routeGeneration;
            const expectedSelection = selectionGeneration;
            void refreshSelectedPipeline(
              expectedOwner,
              expectedRepo,
              refreshingId,
              expectedRoute,
              expectedSelection,
            );
            // A job publishes its artifact when it succeeds, so the list grows
            // while the pipeline is still running — polling only the pipeline
            // would leave the section empty until the user clicked away and back.
            void loadArtifacts(expectedOwner, expectedRepo, refreshingId);
            if (showLogPanel && selectedJob && activeLogClaim) {
              void syncJobLog(expectedOwner, expectedRepo, refreshingId, selectedJob.id,
                expectedRoute, expectedSelection, activeLogClaim);
            }
          }
        }, 5000);
      }
    } else {
      if (refreshInterval) { clearInterval(refreshInterval); refreshInterval = null; }
    }
  });

  function isCurrentRoute(expectedOwner: string, expectedRepo: string, expectedRoute: number): boolean {
    return routeGeneration === expectedRoute && owner === expectedOwner && repo === expectedRepo;
  }

  function isCurrentSelection(
    expectedOwner: string,
    expectedRepo: string,
    pipelineId: number,
    expectedRoute: number,
    expectedSelection: number,
  ): boolean {
    return isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)
      && selectionGeneration === expectedSelection
      && selectedPipelineId === pipelineId;
  }

  function claimPipeline(id: number): boolean {
    if (busyPipelineIds.has(id)) return false;
    busyPipelineIds = new Set(busyPipelineIds).add(id);
    return true;
  }

  function releasePipeline(id: number): void {
    const next = new Set(busyPipelineIds);
    next.delete(id);
    busyPipelineIds = next;
  }

  function claimJob(id: number): boolean {
    if (busyJobIds.has(id)) return false;
    busyJobIds = new Set(busyJobIds).add(id);
    return true;
  }

  function releaseJob(id: number): void {
    const next = new Set(busyJobIds);
    next.delete(id);
    busyJobIds = next;
  }

  /** The pipeline `?pipeline=<id>` names, when it names a valid id. */
  function linkedPipelineId(): number | null {
    return linkedId(page.url.searchParams.get('pipeline'));
  }

  /** Another page of the list. The pipeline a link named stays in the address. */
  function pageHref(number: number): string {
    return listHref(`/${owner}/${repo}/pipelines`, number, {
      pipeline: page.url.searchParams.get('pipeline') ?? undefined,
    });
  }

  async function loadPipelines(expectedOwner: string, expectedRepo: string, expectedPage = currentPage) {
    const claim = pipelineListRequests.begin(expectedOwner, expectedRepo);
    try {
      // The pipeline that is open stays on the screen while its list changes.
      loading = pipelineList.length === 0;
      const pipeResult = await pipelines.list(expectedOwner, expectedRepo, expectedPage);
      if (!pipelineListRequests.owns(claim, owner, repo)) return;
      if (await leftForLastPage(expectedPage, pipeResult, pageHref)) return;
      totalPages = pipeResult.pagination?.total_pages ?? 1;
      pipelineList = pipeResult.data;
      listError = '';
      if (selectedPipelineId === null) {
        // A link names its pipeline — the API's `html_url` is
        // `…/pipelines?pipeline=<id>`, and that one may be older than the
        // first page. Without one, the newest pipeline opens.
        const target = linkedPipelineId() ?? pipelineList[0]?.id;
        if (target !== undefined) {
          await selectPipeline(target, expectedOwner, expectedRepo, routeGeneration);
        }
      }
    } catch (e: any) {
      if (pipelineListRequests.owns(claim, owner, repo)) {
        listError = e.message;
        totalPages = null;
      }
    } finally {
      if (pipelineListRequests.owns(claim, owner, repo)) loading = false;
    }
  }

  async function loadTriggerRefs(expectedOwner: string, expectedRepo: string) {
    const claim = triggerRefRequests.begin(expectedOwner, expectedRepo);
    try {
      const branches = await repos.branches(expectedOwner, expectedRepo);
      if (!triggerRefRequests.owns(claim, owner, repo)) return;
      triggerBranches = branches;
      triggerRef = branches.find((branch) => branch.is_default)?.name ?? branches[0]?.name ?? '';
      await loadDispatchSchema(triggerRef, expectedOwner, expectedRepo);
    } catch (e: any) {
      if (triggerRefRequests.owns(claim, owner, repo)) error = e.message;
    }
  }

  function initialDispatchValue(input: WorkflowDispatchInput): string {
    if (input.default !== null) return input.default;
    if (input.type === 'boolean') return 'false';
    if (input.type === 'number') return '0';
    if (input.type === 'choice') return input.options[0] ?? '';
    return '';
  }

  async function loadDispatchSchema(ref: string, expectedOwner = owner, expectedRepo = repo) {
    const requestedRef = ref.trim();
    const claim = triggerSchemaRequests.begin(expectedOwner, expectedRepo, requestedRef);
    triggerSchemaRef = '';
    triggerInputDefinitions = [];
    triggerNotes = [];
    triggerInputs = {};
    if (!requestedRef) {
      triggerSchemaLoading = false;
      return;
    }

    triggerSchemaLoading = true;
    try {
      const schema = await pipelines.workflowDispatchSchema(expectedOwner, expectedRepo, requestedRef);
      if (!triggerSchemaRequests.owns(claim, owner, repo, triggerRef.trim())) return;
      const definitions = schema.inputs;
      triggerInputDefinitions = definitions;
      triggerNotes = schema.notes;
      triggerInputs = Object.fromEntries(
        definitions.map((input) => [input.name, initialDispatchValue(input)]),
      );
      triggerSchemaRef = requestedRef;
    } catch (e: any) {
      if (triggerSchemaRequests.owns(claim, owner, repo, triggerRef.trim())) error = e.message;
    } finally {
      if (triggerSchemaRequests.owns(claim, owner, repo, triggerRef.trim())) triggerSchemaLoading = false;
    }
  }

  function updateTriggerRef(value: string) {
    triggerRef = value;
    if (triggerSchemaRef !== value.trim()) {
      triggerSchemaRequests.begin(owner, repo, value.trim());
      triggerSchemaRef = '';
      triggerInputDefinitions = [];
      triggerNotes = [];
      triggerInputs = {};
      triggerSchemaLoading = false;
    }
  }

  function setTriggerInput(name: string, value: string) {
    triggerInputs = { ...triggerInputs, [name]: value };
  }

  async function loadArtifacts(expectedOwner: string, expectedRepo: string, pipelineId: number) {
    const claim = artifactRequests.begin(expectedOwner, expectedRepo, pipelineId);
    artifactsLoading = true;
    try {
      const list = await artifacts.list(expectedOwner, expectedRepo, pipelineId);
      if (!artifactRequests.owns(claim, owner, repo, selectedPipelineId ?? 0)) return;
      artifactList = list;
      artifactsError = '';
    } catch (e: any) {
      if (!artifactRequests.owns(claim, owner, repo, selectedPipelineId ?? 0)) return;
      // An empty list is a normal state — no job declared `artifacts:` — so it
      // must not be reported as a failure. A failure, on the other hand, must
      // not look like an empty list: the retention page would then be offering
      // to expire files the user was told do not exist.
      artifactList = [];
      artifactsError = e.message;
    } finally {
      if (artifactRequests.owns(claim, owner, repo, selectedPipelineId ?? 0)) artifactsLoading = false;
    }
  }

  async function downloadArtifact(artifact: CiArtifact) {
    if (downloadingArtifactId !== null || selectedPipelineId === null) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPipelineId = selectedPipelineId;
    const expectedRoute = routeGeneration;
    const expectedSelection = selectionGeneration;
    downloadingArtifactId = artifact.id;
    try {
      await artifacts.download(artifact.id, artifact.name);
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) artifactsError = '';
    } catch (e: any) {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) {
        artifactsError = t('pipeline.artifact_download_failed', { name: artifact.name, reason: e.message });
      }
    } finally {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) {
        downloadingArtifactId = null;
      }
    }
  }

  async function deleteArtifact(artifact: CiArtifact) {
    // Irreversible and it takes the bytes with it, so the confirmation names
    // the artifact rather than asking a generic "are you sure".
    if (!(await confirmer.ask({
      title: t('pipeline.artifact_delete'),
      message: t('pipeline.artifact_delete_confirm', { name: artifact.name }),
      confirmLabel: t('pipeline.artifact_delete'),
    }))) return;
    if (
      deletingArtifactId !== null
      || downloadingArtifactId === artifact.id
      || selectedPipelineId === null
    ) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPipelineId = selectedPipelineId;
    const expectedRoute = routeGeneration;
    const expectedSelection = selectionGeneration;
    artifactRequests.begin(expectedOwner, expectedRepo, expectedPipelineId);
    deletingArtifactId = artifact.id;
    try {
      await artifacts.remove(artifact.id);
      if (!isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) return;
      // Polling can start while deletion is in flight.  Fence it out before
      // publishing the authoritative removal, otherwise its older list can
      // resurrect the deleted row on the current selection.
      artifactRequests.begin(expectedOwner, expectedRepo, expectedPipelineId);
      artifactsLoading = false;
      artifactList = artifactList.filter((entry) => entry.id !== artifact.id);
      artifactsError = '';
    } catch (e: any) {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) {
        artifactsError = t('pipeline.artifact_delete_failed', { name: artifact.name, reason: e.message });
      }
    } finally {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) {
        deletingArtifactId = null;
      }
    }
  }

  function artifactSize(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes < 0) return '—';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
      value /= 1024;
      unit += 1;
    }
    return `${unit === 0 ? value : value.toFixed(1)} ${units[unit]}`;
  }

  async function refreshSelectedPipeline(
    expectedOwner: string,
    expectedRepo: string,
    id: number,
    expectedRoute: number,
    expectedSelection: number,
  ) {
    const claim = pipelineDetailRequests.begin(expectedOwner, expectedRepo, id);
    try {
      const detail = await pipelines.get(expectedOwner, expectedRepo, id);
      if (
        pipelineDetailRequests.owns(claim, owner, repo, selectedPipelineId ?? 0)
        && isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)
      ) {
        selectedPipeline = normalizePipelineDetail(detail);
        detailError = '';
      }
    } catch (e: any) {
      if (
        pipelineDetailRequests.owns(claim, owner, repo, selectedPipelineId ?? 0)
        && isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)
      ) {
        detailError = e.message;
      }
    }
  }

  async function selectPipeline(
    id: number,
    expectedOwner = owner,
    expectedRepo = repo,
    expectedRoute = routeGeneration,
  ) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    selectionGeneration += 1;
    disconnectJobLogSocket();
    activeLogClaim = null;
    logOffset = 0;
    jobRequests.begin(expectedOwner, expectedRepo, `${id}:0`);
    const claim = pipelineDetailRequests.begin(expectedOwner, expectedRepo, id);
    selectedPipelineId = id;
    selectedPipeline = null;
    detailError = '';
    selectedJob = null;
    busyPipelineIds = new Set();
    busyJobIds = new Set();
    showLogPanel = false;
    artifactRequests.begin(expectedOwner, expectedRepo, id);
    artifactList = [];
    artifactsError = '';
    artifactsLoading = false;
    downloadingArtifactId = null;
    deletingArtifactId = null;
    try {
      const detail = await pipelines.get(expectedOwner, expectedRepo, id);
      if (!pipelineDetailRequests.owns(claim, owner, repo, selectedPipelineId ?? 0)) return;
      selectedPipeline = normalizePipelineDetail(detail);
      await loadArtifacts(expectedOwner, expectedRepo, id);
    } catch (e: any) {
      if (pipelineDetailRequests.owns(claim, owner, repo, selectedPipelineId ?? 0)) detailError = e.message;
    }
  }

  async function handleTrigger(event?: SubmitEvent) {
    event?.preventDefault();
    const requestedRef = triggerRef.trim();
    if (
      triggering ||
      triggerSchemaLoading ||
      !requestedRef ||
      triggerSchemaRef !== requestedRef
    ) return;

    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const expectedInputs = { ...triggerInputs };
    triggering = true;
    error = '';
    try {
      const created = await pipelines.trigger(expectedOwner, expectedRepo, requestedRef, expectedInputs);
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
      // The new one is at the top of the first page.
      if (currentPage > 1) await goto(pageHref(1), { reset: false });
      else await loadPipelines(expectedOwner, expectedRepo);
      await selectPipeline(created.id, expectedOwner, expectedRepo, expectedRoute);
    } catch (e: any) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) error = e.message;
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) triggering = false;
    }
  }

  async function handleRetry(id: number) {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const expectedSelection = selectionGeneration;
    if (!claimPipeline(id)) return;
    if (selectedPipelineId === id) pipelineDetailRequests.begin(expectedOwner, expectedRepo, id);
    try {
      await pipelines.retry(expectedOwner, expectedRepo, id);
      if (!isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)) return;
      await loadPipelines(expectedOwner, expectedRepo);
      if (isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)) {
        await selectPipeline(id, expectedOwner, expectedRepo, expectedRoute);
      }
    } catch (e: any) {
      if (isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)) error = e.message;
    } finally {
      if (isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)) releasePipeline(id);
    }
  }

  async function handleCancel(id: number) {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const expectedSelection = selectionGeneration;
    if (!claimPipeline(id)) return;
    pipelineDetailRequests.begin(expectedOwner, expectedRepo, id);
    try {
      await pipelines.cancel(expectedOwner, expectedRepo, id);
      if (isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection) && selectedPipeline) {
        // A poll may have started after the mutation began.  Invalidate it
        // before publishing the terminal state so it cannot restore "running".
        pipelineDetailRequests.begin(expectedOwner, expectedRepo, id);
        selectedPipeline = { ...selectedPipeline, status: 'canceled' };
      }
    } catch (e: any) {
      if (isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)) error = e.message;
    } finally {
      if (isCurrentSelection(expectedOwner, expectedRepo, id, expectedRoute, expectedSelection)) releasePipeline(id);
    }
  }

  function waitText({ waitsFor, name }: Exclude<PersonGate, { ready: true }>): string {
    switch (waitsFor) {
      case 'stage': return t('pipeline.job_waits.stage', { name });
      case 'jobs': return t('pipeline.job_waits.jobs', { name });
      case 'approval': return t('pipeline.job_waits.approval', { name });
      case 'pipeline': return t('pipeline.job_waits.pipeline', { name });
      case 'group_over': return t('pipeline.job_waits.group_over');
      case 'sign_in': return t('pipeline.job_waits.sign_in');
      case 'no_write_access': return t('pipeline.job_waits.no_write_access');
      case 'not_an_approver': return t('pipeline.job_waits.not_an_approver');
      case 'already_approved': return t('pipeline.job_waits.already_approved');
      case 'held_code': return t('pipeline.job_waits.held_code');
      case 'no_environment': return t('pipeline.job_waits.no_environment');
      default: return t('pipeline.job_waits.turn');
    }
  }

  async function handlePlay(jobId: number) {
    if (!selectedPipeline || !claimJob(jobId)) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPipelineId = selectedPipeline.id;
    const expectedRoute = routeGeneration;
    const expectedSelection = selectionGeneration;
    pipelineDetailRequests.begin(expectedOwner, expectedRepo, expectedPipelineId);
    try {
      await pipelines.play(expectedOwner, expectedRepo, expectedPipelineId, jobId);
      if (!isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) return;
      await selectPipeline(expectedPipelineId, expectedOwner, expectedRepo, expectedRoute);
    } catch (e: any) {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) error = e.message;
    } finally {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) releaseJob(jobId);
    }
  }

  async function handleApprove(jobId: number) {
    if (!selectedPipeline || !claimJob(jobId)) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPipelineId = selectedPipeline.id;
    const expectedRoute = routeGeneration;
    const expectedSelection = selectionGeneration;
    pipelineDetailRequests.begin(expectedOwner, expectedRepo, expectedPipelineId);
    try {
      await pipelines.approve(expectedOwner, expectedRepo, expectedPipelineId, jobId);
      if (!isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) return;
      await selectPipeline(expectedPipelineId, expectedOwner, expectedRepo, expectedRoute);
    } catch (e: any) {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) error = e.message;
    } finally {
      if (isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)) releaseJob(jobId);
    }
  }

  async function viewJobLog(jobId: number) {
    if (!selectedPipeline) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPipelineId = selectedPipeline.id;
    const expectedRoute = routeGeneration;
    const expectedSelection = selectionGeneration;
    const jobIdentity = `${expectedPipelineId}:${jobId}`;
    disconnectJobLogSocket();
    const claim = jobRequests.begin(expectedOwner, expectedRepo, jobIdentity);
    try {
      const job = selectedPipeline.stages.flatMap((stage: any) => stage.jobs || [])
        .find((entry: any) => entry.id === jobId);
      if (!job) throw new Error('job not found');
      if (
        !jobRequests.owns(claim, owner, repo, `${selectedPipelineId ?? 0}:${jobId}`)
        || !isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)
      ) return;
      selectedJob = job;
      logContent = '';
      logRemovedAt = job.log_removed_at ?? null;
      logOffset = 0;
      selectedStep = null;
      stepLog = '';
      stepLogError = '';
      activeLogClaim = claim;
      showLogPanel = true;
      startJobLogStream(
        expectedOwner,
        expectedRepo,
        expectedPipelineId,
        jobId,
        expectedRoute,
        expectedSelection,
        claim,
      );
      await syncJobLog(expectedOwner, expectedRepo, expectedPipelineId, jobId,
        expectedRoute, expectedSelection, claim);
    } catch (e: any) {
      if (
        !jobRequests.owns(claim, owner, repo, `${selectedPipelineId ?? 0}:${jobId}`)
        || !isCurrentSelection(expectedOwner, expectedRepo, expectedPipelineId, expectedRoute, expectedSelection)
      ) return;
      disconnectJobLogSocket();
      logContent = t('pipeline.log.load_failed', { error: e.message });
      logStreamStatus = 'error';
      showLogPanel = true;
    }
  }

  async function showStep(number: number | null) {
    selectedStep = number;
    stepLog = '';
    stepLogError = '';
    if (number === null || !selectedJob || selectedPipelineId === null) return;
    const [expectedOwner, expectedRepo, pipelineId, jobId] = [owner, repo, selectedPipelineId, selectedJob.id];
    const isShown = () =>
      selectedStep === number && selectedJob?.id === jobId && owner === expectedOwner && repo === expectedRepo;
    try {
      const step = await pipelines.jobStepLog(expectedOwner, expectedRepo, pipelineId, jobId, number);
      if (!isShown()) return;
      stepLog = step.content;
      logRemovedAt = step.log_removed_at ?? null;
    } catch (e: any) {
      if (isShown()) stepLogError = t('pipeline.log.step_load_failed', { error: e.message });
    }
  }

  function closeLog() {
    if (selectedPipelineId !== null) {
      jobRequests.begin(owner, repo, `${selectedPipelineId}:0`);
    }
    disconnectJobLogSocket();
    activeLogClaim = null;
    showLogPanel = false;
    selectedJob = null;
  }

  function startJobLogStream(
    expectedOwner: string,
    expectedRepo: string,
    pipelineId: number,
    jobId: number,
    expectedRoute: number,
    expectedSelection: number,
    claim: RepositoryResourceRequestClaim<string>,
  ) {
    logStreamStatus = 'idle';
    logStreamError = '';
    logSocket = connectJobLogWebSocket(
      jobId,
      (_chunk, replaced) => {
        if (replaced) logResetPending = true;
        void syncJobLog(
          expectedOwner,
          expectedRepo,
          pipelineId,
          jobId,
          expectedRoute,
          expectedSelection,
          claim,
        );
      },
      (status) => {
        if (!ownsJobIntent(claim, expectedOwner, expectedRepo, pipelineId, jobId, expectedRoute, expectedSelection)) return;
        logStreamStatus = status;
        if (status === 'connected') void syncJobLog(expectedOwner, expectedRepo, pipelineId, jobId,
          expectedRoute, expectedSelection, claim);
      },
      () => {
        if (!ownsJobIntent(claim, expectedOwner, expectedRepo, pipelineId, jobId, expectedRoute, expectedSelection)) return;
        logStreamStatus = 'error';
        logStreamError = t('pipeline.log.stream_failed');
      },
    );
  }

  function ownsJobIntent(
    claim: RepositoryResourceRequestClaim<string>,
    expectedOwner: string,
    expectedRepo: string,
    pipelineId: number,
    jobId: number,
    expectedRoute: number,
    expectedSelection: number,
  ): boolean {
    return jobRequests.owns(claim, owner, repo, `${selectedPipelineId ?? 0}:${jobId}`)
      && selectedJob?.id === jobId
      && isCurrentSelection(expectedOwner, expectedRepo, pipelineId, expectedRoute, expectedSelection);
  }

  async function syncJobLog(
    expectedOwner: string,
    expectedRepo: string,
    pipelineId: number,
    jobId: number,
    expectedRoute: number,
    expectedSelection: number,
    claim: RepositoryResourceRequestClaim<string>,
  ) {
    if (!ownsJobIntent(
      claim,
      expectedOwner,
      expectedRepo,
      pipelineId,
      jobId,
      expectedRoute,
      expectedSelection,
    )) return;
    if (logSyncingClaim === claim) { logSyncRequestedClaim = claim; return; }
    logSyncingClaim = claim;
    try {
      do {
        logSyncRequestedClaim = null;
        const [shownStep, shown] = [selectedStep, shownLog];
        let more = true;
        while (more) {
          if (logResetPending) {
            logResetPending = false;
            logOffset = 0;
            logContent = '';
          }
          const slice = await pipelines.jobLog(expectedOwner, expectedRepo, pipelineId, jobId, logOffset);
          if (!ownsJobIntent(claim, expectedOwner, expectedRepo, pipelineId, jobId,
            expectedRoute, expectedSelection)) return;
          // Read before the log was replaced: start over.
          if (logResetPending) continue;
          logRemovedAt = slice.log_removed_at ?? null;
          if (slice.total_length < logOffset) {
            logOffset = 0;
            logContent = '';
            continue;
          }
          if (slice.next_offset < logOffset) throw new Error('invalid log offset');
          logContent += slice.content;
          logOffset = slice.next_offset;
          more = logOffset < slice.total_length;
          if (more && !slice.content) throw new Error('empty log slice');
        }
        // What a step that has ended printed does not grow, and stays where it is read.
        if (selectedStep === shownStep && shownLog !== shown) requestAnimationFrame(() => {
          if (logContentEl) logContentEl.scrollTop = logContentEl.scrollHeight;
        });
      } while (logSyncRequestedClaim === claim);
    } catch (e: any) {
      if (ownsJobIntent(claim, expectedOwner, expectedRepo, pipelineId, jobId,
        expectedRoute, expectedSelection)) {
        logStreamStatus = 'error';
        logStreamError = e.message;
      }
    } finally {
      if (logSyncingClaim === claim) logSyncingClaim = null;
    }
  }

  function disconnectJobLogSocket() {
    if (logSocket) {
      logSocket.close();
      logSocket = null;
    }
    logStreamStatus = 'idle';
    logStreamError = '';
  }

  function duration(start: string | null, end?: string | null) {
    if (!start) return '-';
    const s = parseServerTime(start).getTime();
    const e = end ? parseServerTime(end).getTime() : Date.now();
    const sec = Math.floor((e - s) / 1000);
    if (sec < 60) return sec + 's';
    if (sec < 3600) return Math.floor(sec / 60) + 'm ' + (sec % 60) + 's';
    return Math.floor(sec / 3600) + 'h ' + Math.floor((sec % 3600) / 60) + 'm';
  }

  function statusIcon(status: string): string {
    switch (status) {
      case 'success': return '✓';
      case 'failed': case 'failure': case 'error': return '✗';
      case 'running': return '⟳';
      case 'manual': return '▶';
      case 'waiting_approval': return '⏳';
      case 'canceled': return '−';
      case 'skipped': return '○';
      default: return '●';
    }
  }

  function statusColor(status: string): string {
    switch (status) {
      case 'success': return 'var(--green)';
      case 'failed': case 'failure': case 'error': return 'var(--red)';
      case 'running': return 'var(--accent)';
      case 'canceled': return 'var(--text-muted)';
      case 'skipped': return 'var(--text-muted)';
      default: return 'var(--yellow)';
    }
  }

  function isRunning(s: string) { return s === 'running' || s === 'pending'; }

  function openJobByKey(e: KeyboardEvent, jobId: number) {
    // A key pressed on a button or a link of the card is theirs.
    if (e.target !== e.currentTarget) return;
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      viewJobLog(jobId);
    }
  }

  onDestroy(() => {
    if (refreshInterval) clearInterval(refreshInterval);
    disconnectJobLogSocket();
  });

  function selectPipelineByKey(e: KeyboardEvent, id: number) {
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      selectPipeline(id);
    }
  }

</script>

<svelte:head>
  <title>{t('pipeline.page_title')} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="pipelines" />

  {#if canWrite}
  <form class="pipeline-trigger" onsubmit={handleTrigger}>
    <div class="trigger-field">
      <label for="pipeline-trigger-ref">{t('pipeline.run_ref')}</label>
      <input
        id="pipeline-trigger-ref"
        list="pipeline-trigger-refs"
        value={triggerRef}
        oninput={(event) => updateTriggerRef(event.currentTarget.value)}
        onchange={() => { error = ''; void loadDispatchSchema(triggerRef); }}
        placeholder={t('pipeline.run_ref_placeholder')}
        autocomplete="off"
        disabled={triggering}
        required
      />
      <datalist id="pipeline-trigger-refs">
        {#each triggerBranches as branch}
          <option value={branch.name}></option>
        {/each}
      </datalist>
    </div>
    {#if triggerSchemaLoading}
      <span class="trigger-schema-loading">{t('common.loading')}</span>
    {:else}
      {#each triggerInputDefinitions as input (input.name)}
        <div class="trigger-field">
          <label for={`pipeline-trigger-input-${input.name}`}>
            {input.name}{input.required ? '\u00a0*' : ''}
          </label>
          {#if input.type === 'boolean'}
            <input
              id={`pipeline-trigger-input-${input.name}`}
              class="trigger-checkbox"
              type="checkbox"
              checked={triggerInputs[input.name] === 'true'}
              onchange={(event) => setTriggerInput(input.name, event.currentTarget.checked ? 'true' : 'false')}
              disabled={triggering}
            />
          {:else if input.type === 'choice'}
            <select
              id={`pipeline-trigger-input-${input.name}`}
              value={triggerInputs[input.name] ?? ''}
              onchange={(event) => setTriggerInput(input.name, event.currentTarget.value)}
              disabled={triggering}
              required={input.required}
            >
              {#each input.options as option}
                <option value={option}>{option}</option>
              {/each}
            </select>
          {:else}
            <input
              id={`pipeline-trigger-input-${input.name}`}
              type={input.type === 'number' ? 'number' : 'text'}
              step={input.type === 'number' ? 'any' : undefined}
              value={triggerInputs[input.name] ?? ''}
              oninput={(event) => setTriggerInput(input.name, event.currentTarget.value)}
              disabled={triggering}
              required={input.required}
            />
          {/if}
          {#if input.description}
            <small>{input.description}</small>
          {/if}
        </div>
      {/each}
    {/if}
    <button
      type="submit"
      class="btn-primary"
      disabled={
        triggering ||
        triggerSchemaLoading ||
        !triggerRef.trim() ||
        triggerSchemaRef !== triggerRef.trim()
      }
      aria-busy={triggering || triggerSchemaLoading}
    >
      {triggering ? t('pipeline.starting') : t('pipeline.run_pipeline')}
    </button>
    {#each triggerNotes as note (note.path)}
      <p class="trigger-note">{note.reason}</p>
    {/each}
  </form>
  {/if}

  {#if error || detailError || listError}
    <ErrorBanner message={error || detailError || listError} />
  {/if}

  {#if loading}
    <p class="text-secondary">{t('common.loading')}</p>
  {:else if pipelineList.length === 0}
    <div class="empty">
      <p>{t('pipeline.no_pipelines')}</p>
      <p class="text-secondary">{t('pipeline.hint', { file: t('pipeline.file') })}</p>
    </div>
  {:else}
    <div class="pipeline-layout">
      <!-- Pipeline list -->
      <div class="pipeline-list">
        <h3>{t('repo.tabs.pipelines')}</h3>
        <div class="list-scroll">
          {#each pipelineList as p}
            <div
              class="pipeline-item"
              class:active={selectedPipelineId === p.id}
              onclick={() => selectPipeline(p.id)}
              onkeydown={(e) => selectPipelineByKey(e, p.id)}
              role="button"
              tabindex="0"
            >
              <PipelineBadge status={p.status} />
              <div class="pipeline-info">
                <div class="pipeline-msg truncate">{p.run_name || p.commit_message || '#' + p.id}</div>
                <div class="pipeline-meta">
                  <span class="mono">{p.commit_sha?.slice(0, 7)}</span>
                  <span>{duration(p.started_at, p.finished_at)}</span>
                </div>
              </div>
            </div>
          {/each}
        </div>
        <Pagination page={currentPage} {totalPages} href={pageHref} label={t('repo.tabs.pipelines')} />
      </div>

      <!-- Pipeline detail -->
      <div class="pipeline-detail">
        {#if selectedPipeline}
          <div class="detail-header">
            <h2>{t('pipeline.detail_title', { id: String(selectedPipeline.id) })}</h2>
            <PipelineBadge status={selectedPipeline.status} />
            <div class="detail-actions">
              {#if canWrite && (selectedPipeline.status === 'failed' || selectedPipeline.status === 'failure' || selectedPipeline.status === 'error')}
                <button class="btn-outline" disabled={busyPipelineIds.has(selectedPipeline.id)} onclick={() => handleRetry(selectedPipeline.id)}>{t('pipeline.retry')}</button>
              {/if}
              {#if canWrite && (selectedPipeline.status === 'running' || selectedPipeline.status === 'pending' || selectedPipeline.status === 'manual' || selectedPipeline.status === 'waiting_approval')}
                <button class="btn-outline btn-danger" disabled={busyPipelineIds.has(selectedPipeline.id)} onclick={() => handleCancel(selectedPipeline.id)}>{t('pipeline.cancel')}</button>
              {/if}
            </div>
          </div>

          <div class="detail-info">
            <div><span class="text-secondary">{t('pipeline.commit')}:</span> <code>{selectedPipeline.commit_sha?.slice(0, 7)}</code></div>
            <div><span class="text-secondary">{t('pipeline.branch')}:</span> {selectedPipeline.ref}</div>
            <div><span class="text-secondary">{t('pipeline.duration')}:</span> {duration(selectedPipeline.started_at, selectedPipeline.finished_at)}</div>
            {#if selectedPipeline.waits_for && selectedPipeline.status !== 'canceled'}
              <div class="waits-for">{t('pipeline.waits_for', { id: String(selectedPipeline.waits_for) })}</div>
            {/if}
            {#if selectedPipeline.status === 'skipped'}
              <div class="all-skipped">{t('pipeline.all_skipped')}</div>
            {/if}
          </div>

          <!-- Pipeline Flow Visualization -->
          {#if selectedPipeline.stages?.length > 0}
            <div class="pipeline-flow">
              {#each selectedPipeline.stages as stage, si}
                <div class="flow-stage">
                  <!-- Stage header -->
                  <div class="stage-label">
                    <span class="stage-dot" style="background:{statusColor(stage.status)}"></span>
                    <span class="stage-name">{stage.name}</span>
                    <span class="stage-dur">{duration(stage.started_at, stage.finished_at)}</span>
                  </div>

                  <!-- Connector arrow between stages -->
                  {#if si < selectedPipeline.stages.length - 1}
                    <div class="stage-connector">
                      <svg width="16" height="24" viewBox="0 0 16 24">
                        <line x1="8" y1="0" x2="8" y2="20" stroke="var(--border)" stroke-width="2"/>
                        <polyline points="2,16 8,22 14,16" fill="none" stroke="var(--border)" stroke-width="2"/>
                      </svg>
                    </div>
                  {/if}

                  <!-- Jobs in this stage -->
                  <div class="jobs-flow">
                    {#each stage.jobs as job}
                      {@const gate = personGate(selectedPipeline, stage, job)}
                      <div class="job-card" class:running={job.status === 'running'} class:failed={job.status === 'failed' || job.status === 'failure' || job.status === 'error'} onclick={() => viewJobLog(job.id)} onkeydown={(e) => openJobByKey(e, job.id)} role="button" tabindex="0">
                        <div class="job-status-icon" style="color:{statusColor(job.status)}">
                          {#if job.status === 'running'}
                            <span class="spin">{statusIcon(job.status)}</span>
                          {:else}
                            {statusIcon(job.status)}
                          {/if}
                        </div>
                        <div class="job-body">
                          <span class="job-name">{job.display_name ?? job.name}</span>
                          {#if job.display_name}<span class="job-id">{job.name}</span>{/if}
                          {#if job.environment_name}<span class="environment-name">🚀 {job.environment_name}</span>{/if}
                          {#if isHttpUrl(job.environment_url)}
                            <a class="environment-url" href={job.environment_url} target="_blank" rel="noopener noreferrer" title={job.environment_url} onclick={(event) => event.stopPropagation()}>{hostOf(job.environment_url)}</a>
                          {/if}
                          {#if job.if_condition}
                            <span
                              class="job-condition"
                              class:condition-skipped={job.status === 'skipped'}
                              title={`${job.status === 'skipped' ? t('pipeline.condition_skipped') : t('pipeline.condition')}: ${job.if_condition}`}
                            >if</span>
                          {/if}
                          <span class="job-dur">{duration(job.started_at, job.finished_at)}</span>
                        </div>
                        {#if job.exit_code !== null}
                          <span class="exit-code">{job.exit_code}</span>
                        {/if}
                        {#if gate?.ready && job.status === 'manual'}
                          <button class="play-job" disabled={busyJobIds.has(job.id)} onclick={(event) => { event.stopPropagation(); handlePlay(job.id); }}>{t('pipeline.play_manual')}</button>
                        {/if}
                        {#if gate?.ready && job.status === 'waiting_approval'}
                          <button class="play-job" disabled={busyJobIds.has(job.id)} onclick={(event) => { event.stopPropagation(); handleApprove(job.id); }}>{t('pipeline.approve_environment')}</button>
                        {/if}
                        {#if gate && !gate.ready}
                          <span class="job-waits">{waitText(gate)}</span>
                        {:else if job.waits_for && job.status === 'pending'}
                          <span class="job-waits">{t('pipeline.waits_for', { id: String(job.waits_for) })}</span>
                        {/if}
                      </div>
                    {/each}
                  </div>
                </div>
              {/each}
            </div>
          {:else}
            <p class="text-secondary">{t('pipeline.select_detail')}</p>
          {/if}

          <!-- Artifacts published by this pipeline's jobs -->
          <section class="artifacts">
            <h3>{t('pipeline.artifacts')}</h3>
            {#if artifactsError}
              <ErrorBanner class="artifacts-error" message={t('pipeline.artifacts_load_failed', { reason: artifactsError })} />
            {/if}
            {#if artifactsLoading && artifactList.length === 0}
              <p class="text-secondary">{t('common.loading')}</p>
            {:else if artifactList.length === 0}
              <p class="text-secondary">
                {t('pipeline.artifacts_empty')}
                {t('pipeline.artifacts_hint', { file: t('pipeline.artifacts_field') })}
              </p>
            {:else}
              <ul class="artifact-list">
                {#each artifactList as artifact (artifact.id)}
                  <li class="artifact-row">
                    <span class="artifact-name">{artifact.name}</span>
                    <span class="artifact-size">{artifactSize(artifact.size)}</span>
                    <span class="artifact-created">{formatDate(artifact.created_at)}</span>
                    <span class="artifact-expiry">
                      {t('pipeline.artifact_expires')}:
                      {artifact.expires_at ? formatDate(artifact.expires_at) : t('pipeline.artifact_expires_never')}
                    </span>
                    <button
                      class="btn-outline artifact-download"
                      disabled={downloadingArtifactId !== null || deletingArtifactId === artifact.id}
                      onclick={() => downloadArtifact(artifact)}
                    >{downloadingArtifactId === artifact.id ? t('pipeline.artifact_downloading') : t('pipeline.artifact_download')}</button>
                    {#if canWrite}
                      <button
                        class="btn-outline artifact-delete"
                        disabled={deletingArtifactId !== null || downloadingArtifactId === artifact.id}
                        onclick={() => deleteArtifact(artifact)}
                      >{deletingArtifactId === artifact.id ? t('pipeline.artifact_deleting') : t('pipeline.artifact_delete')}</button>
                    {/if}
                  </li>
                {/each}
              </ul>
            {/if}
          </section>
        {:else}
          <p class="text-secondary">{t('pipeline.select_detail')}</p>
        {/if}
      </div>
    </div>
  {/if}
</div>

<!-- Log Viewer Modal -->
{#if showLogPanel}
  <Modal onclose={closeLog} labelledby="pipeline-log-title" width="800px" padding="0">
    <div class="log-modal">
      <div class="log-header">
        <div>
          <strong id="pipeline-log-title">{selectedJob?.display_name || selectedJob?.name || t('pipeline.log.title')}</strong>
          {#if selectedJob?.display_name}<span class="job-id">{selectedJob.name}</span>{/if}
          {#if selectedJob}
            <PipelineBadge status={selectedJob.status} />
          {/if}
          {#if logStreamStatus === 'connected'}
            <span class="log-live connected">{t('pipeline.log.live')}</span>
          {:else if logStreamStatus === 'closed'}
            <span class="log-live">{t('pipeline.log.closed')}</span>
          {:else if logStreamStatus === 'error'}
            <span class="log-live error" role="alert">{logStreamError || t('common.offline')}</span>
          {/if}
        </div>
        <button class="btn-close" onclick={closeLog} aria-label={t('common.close')}>✕</button>
      </div>
      {#if selectedJob?.if_condition}
        <div class="log-condition">
          <span>{selectedJob.status === 'skipped' ? t('pipeline.condition_skipped') : t('pipeline.condition')}</span>
          <code>{selectedJob.if_condition}</code>
        </div>
      {/if}
      {#if selectedJobSteps.length > 0}
        <nav class="log-steps" aria-label={t('pipeline.log.steps')}>
          <button
            type="button"
            class="log-step"
            class:active={selectedStep === null}
            aria-pressed={selectedStep === null}
            onclick={() => showStep(null)}
          >{t('pipeline.log.all_steps')}</button>
          {#each selectedJobSteps as step (step.number)}
            <button
              type="button"
              class="log-step"
              class:active={selectedStep === step.number}
              aria-pressed={selectedStep === step.number}
              onclick={() => showStep(step.number)}
            >
              <PipelineBadge status={step.status} />
              <span class="log-step-name">{step.number}. {step.name}</span>
              {#if step.status === 'failure' && step.conclusion === 'success'}
                <span class="log-step-note">{t('pipeline.log.continued_on_error')}</span>
              {/if}
            </button>
          {/each}
        </nav>
      {/if}
      {#key selectedStep}
        <pre class="log-content" bind:this={logContentEl}><code>{shownLog || (logRemovedAt
          ? t('pipeline.log.removed', { date: formatDate(logRemovedAt) })
          : t('pipeline.log.empty'))}</code></pre>
      {/key}
    </div>
  </Modal>
{/if}

<ConfirmModal {confirmer} />

<style>
.empty { text-align: center; padding: 48px; color: var(--text-secondary); }

  .pipeline-trigger {
    display: flex;
    align-items: flex-end;
    justify-content: flex-end;
    flex-wrap: wrap;
    gap: 8px;
    margin: 16px 0 24px;
  }
  .trigger-field { display: flex; flex-direction: column; gap: 4px; }
  .pipeline-trigger label { font-size: 13px; color: var(--text-secondary); }
  .pipeline-trigger input,
  .pipeline-trigger select {
    min-width: 240px;
    padding: 7px 10px;
    border: 1px solid var(--control-border);
    border-radius: var(--radius);
    background: var(--bg-primary);
    color: var(--text-primary);
    font-family: var(--font-mono);
  }
  .pipeline-trigger .trigger-checkbox {
    min-width: 0;
    width: 18px;
    height: 18px;
    margin: 7px 0;
    padding: 0;
  }
  .trigger-field small {
    max-width: 240px;
    color: var(--text-muted);
    font-size: 11px;
  }
  .trigger-schema-loading { align-self: center; color: var(--text-muted); font-size: 13px; }
  .trigger-note { flex-basis: 100%; margin: 0; color: var(--text-muted); font-size: 12px; overflow-wrap: anywhere; }
  .pipeline-trigger button { padding: 7px 14px; }
  .pipeline-trigger button:disabled { opacity: 0.6; cursor: default; }

  @media (max-width: 640px) {
    .pipeline-trigger { align-items: stretch; flex-direction: column; }
    .trigger-field,
    .pipeline-trigger input,
    .pipeline-trigger select { min-width: 0; width: 100%; }
    .pipeline-trigger .trigger-checkbox { width: 18px; }
  }

  .pipeline-layout {
    display: grid;
    grid-template-columns: 320px 1fr;
    gap: 24px;
  }
  @media (max-width: 900px) { .pipeline-layout { grid-template-columns: 1fr; } }

  .pipeline-list {
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }
  .list-scroll { overflow-y: auto; max-height: 70vh; }

  h3 { padding: 12px 16px; border-bottom: 1px solid var(--border); font-size: 14px; margin: 0; }

  .pipeline-item {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 10px 16px;
    border-bottom: 1px solid var(--border-light);
    cursor: pointer;
  }
  .pipeline-item:last-child { border-bottom: none; }
  .pipeline-item:hover { background: var(--bg-hover); }
  .pipeline-item.active { background: var(--bg-tertiary); border-left: 3px solid var(--accent); }

  .pipeline-info { flex: 1; min-width: 0; }
  .pipeline-msg { font-size: 13px; font-weight: 500; }
  .pipeline-meta { font-size: 11px; color: var(--text-muted); margin-top: 2px; display: flex; gap: 8px; }

  .pipeline-detail {
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 24px;
  }

  .detail-header { display: flex; align-items: center; gap: 12px; margin-bottom: 16px; }
  h2 { font-size: 20px; margin: 0; }
  .detail-actions { margin-left: auto; display: flex; gap: 8px; }

  .btn-outline {
    padding: 4px 12px; background: none; border: 1px solid var(--border);
    border-radius: var(--radius); color: var(--text-primary); font-size: 12px; cursor: pointer;
  }
  .btn-outline:hover { background: var(--bg-hover); }
  .btn-danger { background: none; border-color: var(--red-dim); color: var(--red); }
  .btn-outline.btn-danger:hover:not(:disabled) { background: var(--danger-bg); border-color: var(--red-dim); color: var(--danger-text); }

  .detail-info {
    display: flex; gap: 24px; font-size: 13px; margin-bottom: 20px;
    padding: 12px 16px; background: var(--bg-primary); border-radius: var(--radius);
    flex-wrap: wrap;
  }
  .detail-info .waits-for, .detail-info .all-skipped { flex-basis: 100%; color: var(--text-secondary); }
  .detail-info code { font-size: 12px; background: var(--bg-tertiary); padding: 1px 6px; border-radius: 3px; }

  /* ── Visual Pipeline Flow ── */
  .pipeline-flow {
    display: flex;
    flex-direction: column;
    gap: 0;
    padding: 8px 0;
  }

  .flow-stage {
    position: relative;
  }

  .stage-label {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 12px;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-primary);
    background: var(--bg-tertiary);
    border-radius: 6px 6px 0 0;
    border: 1px solid var(--border);
    border-bottom: none;
  }
  .stage-dot { width: 8px; height: 8px; border-radius: 50%; display: inline-block; }
  .stage-name { flex: 1; text-transform: uppercase; letter-spacing: 0.5px; font-size: 11px; }
  .stage-dur { font-size: 11px; color: var(--text-muted); font-family: var(--font-mono); }

  .stage-connector {
    display: flex;
    justify-content: center;
    padding: 2px 0;
    height: 28px;
  }

  .jobs-flow {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 4px;
    border: 1px solid var(--border);
    border-radius: 0 0 6px 6px;
    background: var(--bg-primary);
  }

  .job-card {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 2px 10px;
    padding: 8px 12px;
    border-radius: 4px;
    border: none;
    background: transparent;
    cursor: pointer;
    text-align: left;
    width: 100%;
    font-size: 13px;
    transition: background 0.15s;
  }
  .job-card:hover { background: var(--bg-hover); }
  .job-card.running { background: var(--accent-weak); }
  .job-card.failed { background: var(--danger-bg); }

  .job-status-icon { width: 20px; text-align: center; font-size: 14px; flex-shrink: 0; }

  .job-body { flex: 1; display: flex; align-items: center; gap: 8px; min-width: 0; }
  .job-name { flex: 1; font-weight: 500; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .environment-name { color: var(--text-secondary); font-size: 11px; white-space: nowrap; }
  .environment-url { font-size: 11px; overflow-wrap: anywhere; }
  .job-id { color: var(--text-secondary); font-family: var(--font-mono); font-size: 11px; white-space: nowrap; }
  .job-condition {
    border: 1px solid var(--border);
    border-radius: 999px;
    color: var(--text-secondary);
    cursor: help;
    font-family: var(--font-mono);
    font-size: 10px;
    line-height: 16px;
    padding: 0 5px;
  }
  .job-condition.condition-skipped { border-color: var(--text-muted); color: var(--text-muted); }
  .job-dur { font-size: 11px; color: var(--text-secondary); font-family: var(--font-mono); white-space: nowrap; }

  .exit-code {
    font-size: 11px;
    font-family: var(--font-mono);
    padding: 1px 6px;
    border-radius: 3px;
    background: var(--bg-tertiary);
    color: var(--text-muted);
  }
  .play-job {
    padding: 3px 9px; border: 1px solid var(--accent); border-radius: 4px;
    color: var(--accent); background: transparent; cursor: pointer; font-size: 11px;
  }
  .play-job:hover { background: var(--accent-weak); color: var(--accent-weak-text); }
  /* A line of its own, under the job's name and past its status icon. */
  .job-waits { flex-basis: 100%; padding-left: 30px; font-size: 12px; color: var(--text-secondary); }
  .play-job:disabled { opacity: .6; cursor: default; }

  .spin { display: inline-block; animation: spin 1.5s linear infinite; }
  @keyframes spin { from { transform: rotate(0deg); } to { transform: rotate(360deg); } }

  /* ── Log Viewer Modal ── */
  /* The panel, backdrop and focus handling are lib/components/Modal.svelte. */
  .log-modal {
    max-height: 80vh;
    display: flex;
    flex-direction: column;
  }
  .log-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 12px 16px;
    border-bottom: 1px solid var(--border);
    font-size: 14px;
  }
  .log-header > div { display: flex; align-items: center; gap: 8px; }
  .log-condition {
    align-items: baseline;
    background: var(--bg-secondary);
    border-bottom: 1px solid var(--border);
    color: var(--text-secondary);
    display: flex;
    font-size: 12px;
    gap: 10px;
    padding: 8px 16px;
  }
  .log-condition code { color: var(--text-primary); overflow-wrap: anywhere; }
  .log-steps {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 8px 16px;
    border-bottom: 1px solid var(--border);
    max-height: 30vh;
    overflow-y: auto;
  }
  .log-step {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 8px;
    border: none;
    border-radius: var(--radius);
    background: transparent;
    color: var(--text-primary);
    text-align: left;
    cursor: pointer;
    font-size: 13px;
  }
  .log-step:hover { background: var(--bg-secondary); }
  .log-step.active { background: var(--bg-tertiary); font-weight: 600; }
  .log-step-name { overflow-wrap: anywhere; }
  .log-step-note { color: var(--text-secondary); font-size: 12px; }
  .log-live {
    font-size: 11px;
    color: var(--text-muted);
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 2px 8px;
  }
  .log-live.connected { color: var(--green); border-color: color-mix(in srgb, var(--green) 45%, var(--border)); }
  .log-live.error { color: var(--red); border-color: color-mix(in srgb, var(--red) 45%, var(--border)); }
  .btn-close {
    background: none; border: none;
    font-size: 18px; cursor: pointer; color: var(--text-muted);
    padding: 4px 8px; border-radius: 4px;
  }
  .btn-close:hover { background: var(--bg-hover); color: var(--text-primary); }

  .log-content {
    overflow: auto;
    padding: 16px;
    margin: 0;
    font-size: 12px;
    line-height: 1.5;
    background: var(--terminal-bg);
    color: var(--terminal-text);
    border-radius: 0 0 var(--radius-lg) var(--radius-lg);
    white-space: pre-wrap;
    word-break: break-all;
    max-height: 60vh;
  }

  /* ── Artifacts ─────────────────────────────────────────────── */
  .artifacts { margin-top: 20px; }
  .artifacts h3 { margin: 0 0 8px; font-size: 14px; }
  .artifact-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 6px; }
  .artifact-row {
    display: flex;
    align-items: center;
    gap: 12px;
    flex-wrap: wrap;
    padding: 8px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    font-size: 13px;
  }
  .artifact-name { font-weight: 600; word-break: break-all; }
  .artifact-size, .artifact-created, .artifact-expiry { color: var(--text-muted); }
  .artifact-download { margin-left: auto; }
  .artifact-delete { color: var(--red); border-color: var(--red-dim); }
</style>
