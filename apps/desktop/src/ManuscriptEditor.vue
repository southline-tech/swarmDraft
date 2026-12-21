<script setup lang="ts">
/**
 * Manuscript editor (RAD-202): Tiptap with the manuscript schema, the formatting toolbar (RAD-254),
 * and a read-only list of the comments and tracked changes in the document.
 *
 * With `doc`, the editor is bound to that section Y.Doc through y-prosemirror
 * (`collaborativeEditorOptions`): every edit is written to the doc as it is typed, and changes
 * from other writers are content-checked before they apply. `content` opens an unbound snapshot.
 */
import {
  computed,
  inject,
  nextTick,
  onBeforeUnmount,
  onMounted,
  ref,
  shallowRef,
  toRaw,
  useTemplateRef,
  watch,
} from 'vue';
import { forcedPageNarrow, type EditorLayout } from './desk/outline-auto-collapse';
import { EditorContent, useEditor } from '@tiptap/vue-3';
import type { Editor, EditorOptions, JSONContent } from '@tiptap/core';
import { Selection, TextSelection } from '@tiptap/pm/state';
import type { Node as PMNode } from '@tiptap/pm/model';
import type * as Y from 'yjs';
import EditorToolbar from './toolbar/EditorToolbar.vue';
import StatusBar from './status/StatusBar.vue';
import type { ManuscriptSaveView } from './status/save-status';
import { APP_FOOTER_EDITOR_KEY } from './status/app-footer';
import { countWords, watchBookWords } from './status/wordcount';
import { agentDirectory, authorLabel, markAuthorLabel, type AgentName } from './agent-names';
import { clampZoom, loadZoom, saveZoom } from './desk/zoom';
import ReviewPanel from './review/ReviewPanel.vue';
import RightDock from './desk/RightDock.vue';
import HistoryPanel from './history/HistoryPanel.vue';
import type { RightDockTab } from './history/history-dock-state';
import { openDockOnReview } from './history/history-dock-state';
import type { DraftHistoryCompare } from './backend';
import OverlapPopover, { type OverlapEntry } from './review/OverlapPopover.vue';
import {
  DecisionLog,
  keyOf,
  filterChangesById,
  groupChanges,
  changeTypeLabel,
  inForeignInput,
  loadCollapsed,
  resolveCurrent,
  reviewActionFor,
  saveCollapsed,
  step,
  visibleItems,
  withSuggestionReasons,
  authorVisibleInFilter,
  authorsOf,
  cycleAuthorView,
  selectAuthorView,
  selectedChangesLabel,
  viewScopeAnnouncement,
  reviewViewCycleFor,
  type AuthorFilter,
} from './review/review-state';
import FindPanel from './shells/FindPanel.vue';
import ContextMenu from './shells/ContextMenu.vue';
import {
  chapterSplitShortcut,
  contextMenuDisabled,
  runContextMenuAction,
  contextMenuActionForKey,
  type ContextMenuAction,
} from './shells/context-menu';
import SplitChapterPopover from './chapter/SplitChapterPopover.vue';
import {
  splitBlockIndex,
  splitBlockIndexFromPointer,
  splitDisabledAt,
  splitPopoverDefaults,
} from './chapter/chapter-editor';
import { caretStyle } from './toolbar/toolbar';
import ShortcutsSheet from './shells/ShortcutsSheet.vue';
import NamePrompt from './shells/NamePrompt.vue';
import NameColorSection from './settings/NameColorSection.vue';
import { SWATCHES, swatchVar } from './shells/colors';
import {
  loadProfile,
  loadTrackPromptSeen,
  loadTracking,
  saveTrackPromptSeen,
  saveTracking,
  seedProfileForTracking,
} from './settings/prefs';
import { useBookProfile } from './settings/profile-state';
import { useBookTracking } from './settings/tracking-state';
import {
  ariaKeyshortcuts,
  isTrackChangesChord,
  MANUSCRIPT_SHORTCUTS,
  usesPrimaryModifier,
} from './shells/app-shortcuts';
import './shells/shells.css';
import {
  collaborativeEditorOptions,
  AuthorLabels,
  AuthorSuggestionColors,
  CommentAnchorUi,
  refreshCommentAnchorUi,
  FindHighlight,
  FormatTrackChanges,
  HumanTrackChanges,
  Spellcheck,
  applySpellSuggestion,
  refreshSpellcheck,
  invalidateSpellIssue,
  spellIssueAtPos,
  collectReviewItems,
  listSuggestions,
  refreshAuthorLabels,
  refreshSuggestionColors,
  SuggestionOverlap,
  refreshSuggestionOverlap,
  withOutdatedFlags,
  type OverlapCluster,
  manuscriptEditorOptions,
  type Decision,
  type DecisionRecord,
  type ReviewItem,
  type SuggestionItem,
  type SuggestionTarget,
  type CommentRow,
  type SpellIssue,
  buildThreads,
  type CommentThread,
} from '@swarmdraft/editor';
import { spellDictionaryAdd, spellDictionaryIgnore } from './backend';
import { lintBlockText } from './spellcheck/lint';
import SpellMenu from './spellcheck/SpellMenu.vue';
import { loadSpellPrefs, spellcheckEnabled } from './settings/prefs';
import {
  applyHumanReviewDecision,
  persistOutdatedAfterAccept,
  dismissOutdatedOnView,
  persistDismissOutdated,
} from './review/apply';
import { collabColor, setWriterProfileForColors } from './author-colors';
import {
  buildReviewList,
  commentReviewKey,
  isCommentReviewKey,
  loadShowResolved,
  saveShowResolved,
  suggestionItems,
  threadIdFromCommentReviewKey,
  type ReviewListItem,
} from './review/review-inline';
import {
  mergeSectionBookChanges,
  parseBookChangeKey,
  scopeBookChangeKey,
  type BookChapterGroup,
} from './review/review-book';
import { scrollBehavior, scrollElementCenterInRoot } from './review/review-scroll';
import {
  stackMarginNoteTops,
  clampSelectedMarginTop,
  type MarginNoteLayout,
} from './review/margin-note-layout';
import {
  CONTINUOUS_REVIEW_NAV,
  CONTINUOUS_SCROLL_ROOT,
  changeKeyMatches,
} from './continuous-review-nav';
import { COPY_LINK_DISABLED_REASON, writeChangeLink } from './links/link-codec';
import { reviewComposerHasFocus } from './review/review-focus-policy';
import type { ReviewChange } from './review/review-state';
import { SECTION_LOAD_ERROR_COPY } from './errors/map-error';
import type { DocNode } from '@swarmdraft/schema';
import { useDeferredValue } from './a11y/deferred';

const props = defineProps<{
  /** The section's Y.Doc to bind to. When set it wins and `content` is ignored. */
  doc?: Y.Doc;
  /** An unbound snapshot, used only when `doc` is not set. */
  content?: JSONContent;
  /** No editing (e.g. the session is closed); edits would be dropped. */
  readonly?: boolean;
  /** Toolbar/read-only copy when `readonly` is set by the parent (e.g. RAD-237 restore lock). */
  readOnlyReason?: string;
  /** Whether the parent's chapter navigator is showing; reflected on the toolbar's Chapters button. */
  navigatorOpen?: boolean;
  /** aria-controls target for the chapters toggle (#67 rail vs full outline). */
  navigatorControls?: string;
  /** Status bar (RAD-256): the open chapter's title, when known. */
  chapterTitle?: string;
  /** Display-only label above the chapter heading ("Chapter Three"); not part of the doc. */
  chapterLabel?: string;
  /** Every section doc of the manuscript, for the live book word count. */
  /** Every section doc in outline order; re-derived from the outline so adds/deletes show. */
  bookDocs?: readonly Y.Doc[];
  /** The chapter's docs (its own and its scenes'); without it only this doc is counted. */
  chapterDocs?: Y.Doc[];
  /** Manuscript save status for the footer (#204); omitted when unknown. */
  manuscriptSave?: ManuscriptSaveView;
  /** Story notes panel toggle (#204). */
  storyNotesOpen?: boolean;
  storyNotesPanelId?: string;
  /** Display name for a raw author id in the review panel (decisions still key on the id). */
  authorLabels?: (author: string) => AgentName;
  /** Saved author display names keyed by mark author (`agent:<id>`) or bare agent id (#47). */
  authorSavedNames?: Readonly<Record<string, string>>;
  /** Bot rationales for open suggestions in this section (#60). */
  suggestionReasons?: Readonly<Record<string, string>>;
  /** Comment rows for this section; used to label comment lines in the review sidebar (#47). */
  commentRows?: readonly CommentRow[];
  /** Bot comment threads not yet viewed this session (#339). */
  unseenBotComments?: number;
  /** Where the toolbar renders (#84): the parent's full-width row above the side panels. Without
   *  it the toolbar stays inline above the editor body. */
  toolbarTarget?: string;
  /**
   * The parent shows the load error in its own persistent live region (#79); this editor then
   * renders no inline region and reports the error through `load-error` instead.
   */
  externalLoadError?: boolean;
  /** #96: the writer forced the outline open while the review panel shows; the page may then go
   *  down to --ct-page-forced-min-w instead of overflowing the desk. */
  outlineForced?: boolean;
  /** #98: the writer chose "Hide notes" to make room for the outline. */
  notesHidden?: boolean;
  /** One continuous manuscript (#107): body-only slice; chrome lives on the active section. */
  sliceMode?: boolean;
  /** Open book id for spell dictionary / ignore (#159). */
  manuscriptId?: string;
  /** Toolbar draft picker label (#245). */
  draftLabel?: string;
  /** Stored drafts for the toolbar picker (#243). */
  draftRows?: { id: string; title: string }[];
  currentDraftId?: string;
  /** Parent-hosted review column (outside the scroll area). */
  reviewTarget?: string;
  /** Parent-hosted status bar (outside the scroll area). */
  statusTarget?: string;
  /** Optional localStorage for tests (#57). */
  storage?: Pick<Storage, 'getItem' | 'setItem'>;
  /** Override computer display name when seeding profile on first track enable (#57). */
  computerName?: string;
  /** Persisted accept/reject records for this section (#51). */
  decisionRecords?: readonly DecisionRecord[];
  /** Designer evidence (#55 / wp5): start in focus mode for screenshot harness. */
  initialFocusMode?: boolean;
  /** Dev evidence (#36): open find / replace / shortcuts / context menu / tracking on mount. */
  initialFindOpen?: boolean;
  initialFindReplace?: boolean;
  initialShortcutsOpen?: boolean;
  initialContextMenu?: boolean;
  initialTracking?: boolean;
  /** Dev evidence (#36): prefilled find query for screenshots. */
  evidenceFindQuery?: string;
  /** Section id for continuous book-wide review (#210). */
  sectionId?: string;
  /** Book-wide merged changes for the review rail (lead section only). */
  bookChanges?: readonly ReviewChange[];
  bookChapterGroups?: readonly BookChapterGroup[];
  reviewActiveScrollKey?: string | null;
  reviewFollow?: boolean;
  /** Book-wide author filter owned by ContinuousManuscript (#241). */
  authorFilter?: AuthorFilter | null;
  /** Review-link selection (#119). Null shows every change. */
  changeIds?: readonly string[] | null;
  chapterOpsEnabled?: boolean;
  canMergePrevChapter?: boolean;
  chapterNumber?: number;
  splitChapterHint?: boolean;
  splitAcrossThreadIds?: readonly string[];
  /** Right dock: Review | History (#365). */
  rightDockManaged?: boolean;
  rightDockOpen?: boolean;
  rightDockTab?: RightDockTab;
  historyWordCount?: number;
  historyActivityVersion?: number;
  historySave?: ManuscriptSaveView;
  historyPendingReview?: number;
  historyAuthorLabel?: string;
  historyExpandedBotRowId?: string | null;
  historyCompareBanner?: string | null;
  historyCompareSegments?: import('./backend').DraftHistoryCompareSegment[];
  beforeHistoryRestore?: () => void | Promise<void>;
}>();

const showHistoryCompareBody = computed(
  () =>
    !!(
      props.historyCompareBanner &&
      props.historyCompareSegments &&
      props.historyCompareSegments.length > 0
    ),
);
/** `reload` asks the parent to reopen the section from its source (e.g. by re-mounting). */
const emit = defineEmits<{
  change: [doc: JSONContent];
  reload: [];
  /** The toolbar's chapters toggle; the parent owns the navigator. */
  'toggle-navigator': [];
  /** Human accept/reject decisions as recorded (and withdrawn again on undo). */
  decisions: [records: DecisionRecord[], suggestionAuthor?: string];
  /** Focus mode (wp5) on or off; the parent hides its own chrome. */
  'focus-mode': [on: boolean];
  /** The current load error ('' when none, and on unmount); for a parent-hosted live region. */
  'load-error': [message: string];
  /** Desk room and review-panel visibility, for the parent's outline auto-collapse (#92). */
  layout: [layout: EditorLayout];
  /** Writer chose “Ask bot to suggest…” from the editor context menu (#54). */
  'ask-bot': [];
  'toggle-story-notes': [];
  'save-retry': [];
  'open-settings': [];
  'open-agents': [];
  'draft-new': [];
  'draft-import': [];
  'draft-select': [id: string];
  'draft-menu-open': [];
  /** Words before the caret in this section doc (lead editor → parent book page estimate). */
  'caret-words': [count: number];
  /** Writer placed the caret (click or key); scroll-based page estimate stops (#216). */
  'caret-placed': [];
  /** Open suggestions in this section for book-wide aggregation (#210). */
  'open-suggestions': [items: SuggestionItem[]];
  'update:reviewFollow': [on: boolean];
  'update:authorFilter': [filter: AuthorFilter];
  'clear-change-ids': [];
  'comment-reply': [threadId: string, body: string];
  'comment-resolve': [threadId: string, resolved: boolean];
  /** Author opened a bot comment thread in Review (#339). */
  'bot-comment-seen': [threadId: string];
  'split-chapter': [payload: { blockIndex: number; title: string; removeLine: boolean }];
  'merge-prev-chapter': [];
  'find-chapter-breaks': [];
  /** Clipboard result for a change link (#117). The parent shows the toast. */
  'copy-link': [ok: boolean];
  'update:rightDockOpen': [open: boolean];
  'update:rightDockTab': [tab: RightDockTab];
  'toggle-right-dock': [];
  'history-restored': [toast: string];
  'history-open-suggestion': [changeId: string, sectionId: string, botRowId: string];
  'history-close-compare': [];
  'history-compare': [oid: string, data: DraftHistoryCompare, label: string];
}>();

const historyPanelRef = useTemplateRef<{
  closeCompare: () => boolean;
  clearCompare: () => void;
}>('historyPanel');

/** Banner and the History panel both call this (#385).
 * Focus mode remounts the panel outside compare mode, so this click still closes the banner. */
function closeHistoryCompare() {
  const panelClosed = historyPanelRef.value?.closeCompare() ?? false;
  if (!panelClosed) emit('history-close-compare');
}

watch(
  () => props.historyCompareBanner,
  (banner) => {
    // Continuous view passes the banner only to the selected chapter (#385).
    if (!banner) historyPanelRef.value?.clearCompare();
  },
);

const appFooterEditor = inject(APP_FOOTER_EDITOR_KEY, null);
const continuousNav = inject(CONTINUOUS_REVIEW_NAV, null);
const continuousScroll = inject(CONTINUOUS_SCROLL_ROOT, null);

/* UI shells for the audit review (Part of #36). Local view state only: none of these change the
   manuscript, the Y.Doc, the selection or the undo history. */
const findOpen = shallowRef(Boolean(import.meta.env.DEV && props.initialFindOpen));
const findFocusReplace = shallowRef(Boolean(import.meta.env.DEV && props.initialFindReplace));
const menuAt = shallowRef<{
  x: number;
  y: number;
  changeId?: string;
  /** Top-level block under the pointer. Absent when the click missed a paragraph. */
  blockIndex?: number;
} | null>(null);
const spellMenu = shallowRef<{ x: number; y: number; issue: SpellIssue } | null>(null);
const spellPrefs = ref(loadSpellPrefs());
const shortcutsOpen = shallowRef(Boolean(import.meta.env.DEV && props.initialShortcutsOpen));
const focusMode = shallowRef(Boolean(import.meta.env.DEV && props.initialFocusMode));
const prefStore = () => props.storage ?? globalThis.localStorage;
/** Track changes (#57): one book-wide on/off. The lead persists it and may show the tc3 name prompt. */
const storedTracking = loadTracking(prefStore());
/**
 * Dev evidence (`initialTracking`) may show the toggle on for screenshots.
 * Apply that after the persist watch so the synthetic on-state is skipped,
 * while a later user toggle still writes the preference.
 */
const trackingForcedOn = Boolean(import.meta.env.DEV && props.initialTracking) && !storedTracking;
const tracking = useBookTracking(storedTracking);
let skipForcedTrackingPersist = false;
watch(tracking, (on) => {
  // Background sections share the flag. Only the lead writes the preference,
  // so an evidence force-on is not saved by a slice mounted beside it.
  if (props.sliceMode) return;
  if (skipForcedTrackingPersist && on) {
    skipForcedTrackingPersist = false;
    return;
  }
  skipForcedTrackingPersist = false;
  saveTracking(on, prefStore());
});
if (trackingForcedOn && !tracking.value) {
  skipForcedTrackingPersist = true;
  tracking.value = true;
}
/** Shared with every mounted section. Assigning it updates their suggestion author and color. */
const writerProfile = useBookProfile(loadProfile(prefStore()));
const namePromptOpen = shallowRef(false);
const nameColorPromptOpen = shallowRef(false);
const profileColorName = computed(
  () => SWATCHES.find((s) => s.id === writerProfile.value.color)?.name ?? 'Green',
);
watch(writerProfile, (p) => setWriterProfileForColors(p.name, p.color), {
  deep: true,
  immediate: true,
});
const trackSeedFromComputer = computed(() => Boolean(props.computerName?.trim()));
function trackToggleEl() {
  return document.querySelector<HTMLButtonElement>('[data-test="track-changes-toggle"]');
}
function dismissNamePrompt() {
  namePromptOpen.value = false;
  saveTrackPromptSeen(prefStore());
}
function toggleTrackChanges() {
  if (tracking.value) {
    tracking.value = false;
    namePromptOpen.value = false;
    nameColorPromptOpen.value = false;
    return;
  }
  tracking.value = true;
  writerProfile.value = seedProfileForTracking(props.computerName, prefStore());
  if (!loadTrackPromptSeen(prefStore())) namePromptOpen.value = true;
}
function onNamePromptChange() {
  namePromptOpen.value = false;
  nameColorPromptOpen.value = true;
}
function onNameColorPromptClose() {
  nameColorPromptOpen.value = false;
  writerProfile.value = loadProfile(prefStore());
  if (tracking.value && !loadTrackPromptSeen(prefStore())) dismissNamePrompt();
}
const focusModeLive = ref('');
/** Polite SR cue when focus mode toggles (#55); chrome hides with no other feedback. */
function syncFocusMode(on: boolean, announce = true) {
  if (!props.sliceMode || !on) emit('focus-mode', on);
  if (on) window.addEventListener('keydown', onWindowKey);
  else window.removeEventListener('keydown', onWindowKey);
  if (announce) focusModeLive.value = on ? 'Focus mode on.' : 'Focus mode off.';
  // Enter and exit both land focus in the page (#55 Designer, #87 QA).
  void nextTick(() => editor.value?.view.focus());
}
watch(focusMode, (on) => syncFocusMode(on));
watch(
  () => props.sliceMode,
  (isSlice) => {
    if (isSlice && focusMode.value) focusMode.value = false;
  },
);
onMounted(() => {
  if (focusMode.value) syncFocusMode(true, false);
});
onBeforeUnmount(() => window.removeEventListener('keydown', onWindowKey));
const rootEl = useTemplateRef<HTMLElement>('root');
/** Exit keys for focus mode when focus is outside the editor (e.g. on <body>). Events from inside
    the editor root already reach onShellKey, so they are skipped here to avoid a double toggle. */
function onWindowKey(e: KeyboardEvent) {
  if (e.defaultPrevented) return;
  if (shortcutsOpen.value) return;
  if (e.target instanceof Node && rootEl.value?.contains(e.target)) return;
  if (isField(e.target)) return;
  const mod = usesPrimaryModifier(e);
  // An open context menu or Find owns Escape: close it and stay in focus mode (#94).
  if (e.key === 'Escape' && spellMenu.value) {
    e.preventDefault();
    spellMenu.value = null;
  } else if (e.key === 'Escape' && menuAt.value) {
    e.preventDefault();
    menuAt.value = null;
  } else if (e.key === 'Escape' && findOpen.value) {
    e.preventDefault();
    closeFind();
  } else if (mod && !e.shiftKey && !e.altKey && e.key.toLowerCase() === 'f') {
    e.preventDefault();
    findFocusReplace.value = false;
    findOpen.value = true;
  } else if (mod && !e.shiftKey && !e.altKey && e.key.toLowerCase() === 'h') {
    e.preventDefault();
    findFocusReplace.value = true;
    findOpen.value = true;
  } else if (
    (mod && e.shiftKey && e.key.toLowerCase() === 'f') ||
    (e.key === 'Escape' && !shortcutsOpen.value)
  ) {
    e.preventDefault();
    focusMode.value = false;
  }
}
const isField = (t: EventTarget | null) =>
  t instanceof HTMLElement && !!t.closest('input, textarea, select');
function onShellKey(e: KeyboardEvent) {
  if (shortcutsOpen.value) return;
  if (isField(e.target)) return;
  const mod = usesPrimaryModifier(e);
  if (mod && !e.shiftKey && !e.altKey && e.key.toLowerCase() === 'f') {
    e.preventDefault();
    findFocusReplace.value = false;
    findOpen.value = true;
  } else if (mod && !e.shiftKey && !e.altKey && e.key.toLowerCase() === 'h') {
    e.preventDefault();
    findFocusReplace.value = true;
    findOpen.value = true;
  } else if (mod && e.key === '/') {
    e.preventDefault();
    shortcutsOpen.value = true;
  } else if (mod && e.shiftKey && e.key.toLowerCase() === 'f') {
    e.preventDefault();
    focusMode.value = !focusMode.value;
  } else if (e.key === 'Escape' && spellMenu.value) {
    spellMenu.value = null;
  } else if (e.key === 'Escape' && menuAt.value) {
    menuAt.value = null;
  } else if (e.key === 'Escape' && findOpen.value) {
    closeFind();
  } else if (e.key === 'Escape' && focusMode.value && !shortcutsOpen.value) {
    focusMode.value = false;
  } else {
    const ctx = contextMenuActionForKey(e);
    if (ctx) {
      e.preventDefault();
      void runEditorContextAction(ctx);
    }
  }
}
/** Close Find and put focus back in the page, so Escape and the focus-mode keys keep working. */
function closeFind() {
  findOpen.value = false;
  findFocusReplace.value = false;
  void nextTick(() => editor.value?.view.focus());
}
const TRACKED_MARKS = new Set(['suggestion_insert', 'suggestion_delete', 'format_change']);

function trackedChangeId(ed: Editor, pos: number): string | null {
  const spots = pos > 0 ? [pos, pos - 1] : [pos];
  for (const spot of spots) {
    const clamped = Math.max(0, Math.min(spot, ed.state.doc.content.size));
    for (const mark of ed.state.doc.resolve(clamped).marks()) {
      if (!TRACKED_MARKS.has(mark.type.name)) continue;
      const id = String(mark.attrs.id ?? '').trim();
      if (id) return id;
    }
  }
  return null;
}

function changeIdFromContext(ed: Editor, e: MouseEvent): string | undefined {
  const target = e.target;
  if (target instanceof Element) {
    const mark = target.closest(
      'ins[data-suggestion][data-id], del[data-suggestion][data-id], span[data-format-change][data-id]',
    );
    const id = mark?.getAttribute('data-id')?.trim();
    if (id) return id;
  }
  const hit = ed.view.posAtCoords({ left: e.clientX, top: e.clientY });
  if (!hit) return undefined;
  return trackedChangeId(ed, hit.pos) ?? undefined;
}

function openMenu(e: MouseEvent) {
  const ed = editor.value;
  if (ed && !ed.isDestroyed) {
    const hit = ed.view.posAtCoords({ left: e.clientX, top: e.clientY });
    if (hit) {
      const issue = spellIssueAtPos(ed.state, hit.pos);
      if (issue) {
        spellMenu.value = {
          x: Math.min(e.clientX, window.innerWidth - 280),
          y: Math.min(e.clientY, window.innerHeight - 300),
          issue,
        };
        menuAt.value = null;
        return;
      }
    }
  }
  spellMenu.value = null;
  // Body paragraphs split *after* the clicked line; headings still split at it.
  const blockIndex = ed && !ed.isDestroyed ? splitBlockIndexFromPointer(ed, e) : undefined;
  menuAt.value = {
    x: Math.min(e.clientX, window.innerWidth - 280),
    y: Math.min(e.clientY, window.innerHeight - 300),
    changeId: ed && !ed.isDestroyed ? changeIdFromContext(ed, e) : undefined,
    ...(blockIndex != null ? { blockIndex } : {}),
  };
}

async function onSpellSuggest(text: string) {
  const ed = editor.value;
  const menu = spellMenu.value;
  spellMenu.value = null;
  if (!ed || !menu || ed.isDestroyed) return;
  applySpellSuggestion(ed, menu.issue, text);
  void nextTick(() => ed.view.focus());
}

async function onSpellIgnore() {
  const ed = editor.value;
  const menu = spellMenu.value;
  spellMenu.value = null;
  if (!ed || !menu || !props.manuscriptId) return;
  invalidateSpellIssue(ed, menu.issue);
  await spellDictionaryIgnore(props.manuscriptId, menu.issue.word);
  refreshSpellcheck(ed);
}

async function onSpellDictionary() {
  const ed = editor.value;
  const menu = spellMenu.value;
  spellMenu.value = null;
  if (!ed || !menu || !props.manuscriptId) return;
  invalidateSpellIssue(ed, menu.issue);
  await spellDictionaryAdd(props.manuscriptId, menu.issue.word);
  refreshSpellcheck(ed);
}
/** Bumped on selection changes so split checks follow the caret, not the first render. */
const selectionEpoch = ref(0);
function liveSplitDisabled(blockIndex?: number): string | null {
  const e = editor.value;
  if (!e || e.isDestroyed || !props.doc) return 'Read-only';
  const docJson = e.state.doc.toJSON() as DocNode;
  const index =
    blockIndex ??
    (typeof menuAt.value?.blockIndex === 'number' ? menuAt.value.blockIndex : splitBlockIndex(e));
  return splitDisabledAt(e.isEditable, docJson, index);
}
const splitDisabledReason = computed((): string | null => {
  void selectionEpoch.value;
  return liveSplitDisabled();
});
const mergePrevDisabledReason = computed((): string | undefined => {
  const e = editor.value;
  if (!e || e.isDestroyed || !props.doc || !e.isEditable) return 'Read-only';
  if (!props.canMergePrevChapter) return 'No previous chapter';
  return undefined;
});
const menuDisabled = computed(() => {
  const out = new Set(
    contextMenuDisabled(editor.value, {
      splitBlocked: !!splitDisabledReason.value,
      canMergePrev: !!props.canMergePrevChapter,
    }),
  );
  if (!menuAt.value?.changeId) out.add('copy_link');
  return out;
});
const splitPopover = shallowRef<{
  x: number;
  y: number;
  title: string;
  removeLine: boolean;
  blockIndex: number;
} | null>(null);
const splitShortcutStatus = ref<string | null>(null);
let splitShortcutStatusTimer: ReturnType<typeof setTimeout> | undefined;
const splitAcrossSet = computed(() => new Set(props.splitAcrossThreadIds ?? []));
function openSplitPopover(anchor?: { x: number; y: number }, blockIndex?: number) {
  const e = editor.value;
  if (!e || e.isDestroyed || !props.doc) return;
  const docJson = e.state.doc.toJSON() as DocNode;
  const index = blockIndex ?? splitBlockIndex(e);
  if (splitDisabledAt(e.isEditable, docJson, index)) return;
  const defaults = splitPopoverDefaults(e, toRaw(props.doc), props.chapterNumber ?? 1, index);
  const rect = e.view.dom.getBoundingClientRect();
  splitPopover.value = {
    x: anchor?.x ?? rect.left + rect.width / 2 - 140,
    y: anchor?.y ?? rect.top + 80,
    title: defaults.title,
    removeLine: defaults.removeLine,
    blockIndex: defaults.blockIndex,
  };
}
function editorReturnFocus() {
  const e = editor.value;
  if (e && !e.isDestroyed) e.view.focus();
}

function closeSplitPopover() {
  splitPopover.value = null;
  editorReturnFocus();
}

function confirmSplit(payload: { title: string; removeLine: boolean }) {
  const pop = splitPopover.value;
  splitPopover.value = null;
  if (!pop) return;
  emit('split-chapter', {
    blockIndex: pop.blockIndex,
    title: payload.title,
    removeLine: payload.removeLine,
  });
  editorReturnFocus();
}

function flashSplitShortcutStatus(message: string) {
  splitShortcutStatus.value = message;
  clearTimeout(splitShortcutStatusTimer);
  splitShortcutStatusTimer = setTimeout(() => {
    splitShortcutStatus.value = null;
  }, 4000);
}
function jumpToReviewAtSplit() {
  reviewOpen.value = true;
  if (props.rightDockManaged) {
    emit('update:rightDockOpen', true);
    emit('update:rightDockTab', 'review');
  } else {
    collapsed.value = false;
  }
}
function onToggleReviewFromToolbar() {
  if (props.rightDockManaged) {
    const next = openDockOnReview({
      open: props.rightDockOpen ?? true,
      tab: props.rightDockTab ?? 'review',
      lastTab: props.rightDockTab ?? 'review',
    });
    emit('update:rightDockOpen', next.open);
    emit('update:rightDockTab', next.tab);
    reviewOpen.value = true;
    return;
  }
  reviewOpen.value = !reviewOpen.value;
}
function onDockToggleOpen() {
  if (props.rightDockManaged) {
    emit('toggle-right-dock');
    return;
  }
  collapsed.value = !collapsed.value;
}
const menuActiveStyle = computed((): ContextMenuAction | undefined => {
  const e = editor.value;
  if (!e || e.isDestroyed) return undefined;
  const s = caretStyle(e);
  if (s === 'body' || s === 'heading' || s === 'block_quote' || s === 'scene_break') return s;
  return undefined;
});
async function onContextMenuSelect(action: ContextMenuAction) {
  const at = menuAt.value;
  menuAt.value = null;
  if (action === 'copy_link') {
    const id = at?.changeId;
    const ok = id && props.manuscriptId ? await writeChangeLink(props.manuscriptId, id) : false;
    emit('copy-link', ok);
    editor.value?.view.focus();
    return;
  }
  if (action === 'split_chapter') {
    openSplitPopover(at ?? undefined, at?.blockIndex);
    return;
  }
  if (action === 'merge_prev_chapter') {
    emit('merge-prev-chapter');
    return;
  }
  if (action === 'find_chapter_breaks') {
    emit('find-chapter-breaks');
    return;
  }
  await runEditorContextAction(action);
}
async function runEditorContextAction(action: ContextMenuAction) {
  const e = editor.value;
  if (!e || e.isDestroyed) return;
  if (action === 'ask-bot') {
    emit('ask-bot');
    return;
  }
  if (action === 'split_chapter' || action === 'merge_prev_chapter') return;
  if (await runContextMenuAction(e, action)) {
    if (action === 'comment') refreshReview(e);
    void nextTick(() => e.view.focus());
  }
}
/** Review list visibility, driven by the toolbar's review toggle. */
const reviewOpen = shallowRef(true);

/** Page zoom in percent (RAD-255): scales the 6x9 page without reflowing it, persisted per user. */
const zoom = shallowRef(loadZoom());
watch(zoom, (z) => saveZoom(z));

const review = shallowRef<ReviewItem[]>([]);
const selectedCommentId = ref<string | null>(null);
const hoveredCommentId = ref<string | null>(null);
const showResolved = ref(loadShowResolved(prefStore()));
watch(showResolved, (v) => saveShowResolved(v, prefStore()));

function refreshCommentAnchorDecorations() {
  const e = editor.value;
  if (!e || e.isDestroyed) return;
  try {
    refreshCommentAnchorUi(e.view);
  } catch {
    /* view not mounted yet */
  }
}

watch([selectedCommentId, hoveredCommentId], () => {
  void nextTick(refreshCommentAnchorDecorations);
});
const labelAuthor = (author: string) => {
  const resolved = markAuthorLabel(author, props.authorSavedNames);
  if (!props.authorLabels) return resolved;
  const custom = props.authorLabels(author);
  if (resolved.note && !custom.note) return resolved;
  return custom;
};

/** Review step-through (RAD-258). Suggestions in document order, keyed on raw author id. */
const suggestions = shallowRef<SuggestionItem[]>([]);
const outdatedIds = ref(new Set<string>());
const overlapPopover = shallowRef<{
  x: number;
  y: number;
  cluster: OverlapCluster;
  restoreFocus: () => void;
} | null>(null);

/** Map overlap cluster positions into the live doc (reject/accept may shrink the range). */
function clampOverlapSelection(doc: PMNode, from: number, to: number) {
  const max = doc.content.size;
  let a = Math.max(0, Math.min(from, max));
  let b = Math.max(0, Math.min(to, max));
  if (a > b) [a, b] = [b, a];
  return { from: a, to: Math.max(a, b) };
}

/** Return focus to the overlap range in this section without scrolling (#240). */
function focusOverlapCluster(cluster: OverlapCluster) {
  const e = editor.value;
  if (!e || e.isDestroyed) return;
  const { from, to: end } = clampOverlapSelection(
    e.state.doc,
    cluster.from,
    Math.max(cluster.from, cluster.to),
  );
  const tr = e.state.tr
    .setSelection(TextSelection.create(e.state.doc, from, end))
    .setMeta('addToHistory', false);
  e.view.dispatch(tr);
  (e.view.dom as HTMLElement).focus({ preventScroll: true });
}

function closeOverlapPopover() {
  const restore = overlapPopover.value?.restoreFocus;
  overlapPopover.value = null;
  restore?.();
}

function dismissContextOverlay() {
  spellMenu.value = null;
  menuAt.value = null;
  closeOverlapPopover();
  if (splitPopover.value) closeSplitPopover();
}
const localAuthorFilter = shallowRef<AuthorFilter>(null);
const filter = computed({
  get(): AuthorFilter {
    return props.authorFilter !== undefined ? props.authorFilter : localAuthorFilter.value;
  },
  set(v: AuthorFilter) {
    if (props.authorFilter !== undefined) emit('update:authorFilter', v);
    else localAuthorFilter.value = v;
  },
});
const currentKey = shallowRef<string | null>(null);
let currentIndex = -1;
function commentThreadIdFromReviewKey(key: string): string | null {
  return threadIdFromCommentReviewKey(parseBookChangeKey(key)?.changeKey ?? key);
}

function maybeEmitBotCommentSeen(threadId: string | null) {
  if (!threadId) return;
  const rows = props.commentRows ?? [];
  if (rows.some((r) => r.threadId === threadId && r.authorKind === 'agent' && !r.resolvedAt)) {
    emit('bot-comment-seen', threadId);
  }
}

watch(currentKey, (key) => {
  if (!key) {
    hoveredCommentId.value = null;
    return;
  }
  const threadId = commentThreadIdFromReviewKey(key);
  hoveredCommentId.value = threadId;
  maybeEmitBotCommentSeen(threadId);
});
const collapsed = shallowRef(loadCollapsed());
watch(collapsed, (v) => {
  if (!props.rightDockManaged) saveCollapsed(v);
});
watch(
  () => props.rightDockOpen,
  (open) => {
    if (props.rightDockManaged && open !== undefined) collapsed.value = !open;
  },
  { immediate: true },
);
const dockOpen = computed(() =>
  props.rightDockManaged ? (props.rightDockOpen ?? true) : !collapsed.value,
);
const dockTab = computed(() => props.rightDockTab ?? 'review');
const reviewBadgeCount = computed(() => filteredSuggestions.value.length);
watch(
  () => props.changeIds,
  (ids) => {
    if (!ids?.length || props.sliceMode) return;
    reviewOpen.value = true;
    collapsed.value = false;
    if (focusMode.value) focusMode.value = false;
  },
  { immediate: true },
);
const changes = computed(() => {
  const local = groupChanges(suggestions.value);
  if (!props.reviewTarget || props.bookChanges == null) return local;
  if (!props.sectionId) return [...props.bookChanges];
  return mergeSectionBookChanges(props.sectionId, props.bookChanges, suggestions.value);
});
/** Review-link ids. Null shows every change; a selection hides the rest like an author filter. */
const reviewSelection = computed(() =>
  props.changeIds && props.changeIds.length ? props.changeIds : null,
);
/** Margin callouts align to marks in this section's doc only (#212); the rail may stay book-wide. */
const marginChanges = computed(() => {
  const grouped = groupChanges(suggestions.value);
  return reviewSelection.value
    ? filterChangesById(grouped, reviewSelection.value)
    : visibleItems(grouped, filter.value);
});

const commentThreads = computed((): CommentThread[] => {
  const e = editor.value;
  if (!e || e.isDestroyed) return [];
  return buildThreads(
    e.state.doc.toJSON() as DocNode,
    [...(props.commentRows ?? [])],
    splitAcrossSet.value.size ? splitAcrossSet.value : undefined,
  );
});

function reviewListKey(item: ReviewListItem): string {
  // A book-wide suggestion already names its section. Re-scoping it onto the lead
  // chapter makes Accept all and the accept shortcut write the wrong document.
  if (item.kind === 'suggestion' && parseBookChangeKey(item.key)) return item.key;
  const base =
    item.kind === 'comment'
      ? commentReviewKey(item.thread.id)
      : (parseBookChangeKey(item.key)?.changeKey ?? item.key);
  return props.sectionId ? scopeBookChangeKey(props.sectionId, base) : base;
}

function fromOfChange(change: ReviewChange): number {
  const e = editor.value;
  if (!e) return 0;
  const parsed = parseBookChangeKey(change.key);
  const localKey = parsed?.changeKey ?? change.key;
  const item =
    changes.value.find((c) => c.key === change.key) ??
    changes.value.find((c) => (parseBookChangeKey(c.key)?.changeKey ?? c.key) === localKey);
  if (!item) return Number.MAX_SAFE_INTEGER;
  const parts = item.targets
    .map((t) => rangeOf(e, t))
    .filter((r): r is { from: number; to: number } => !!r);
  return parts.length ? Math.min(...parts.map((p) => p.from)) : Number.MAX_SAFE_INTEGER;
}

function fromOfThread(thread: CommentThread): number {
  if (thread.order < 0) return -1;
  const e = editor.value;
  if (!e) return thread.order;
  let from = -1;
  e.state.doc.descendants((n, pos) => {
    if (!n.isText) return true;
    if (n.marks.some((m) => m.type.name === 'comment_anchor' && String(m.attrs.id) === thread.id)) {
      if (from < 0) from = pos;
    }
    return true;
  });
  return from >= 0 ? from : -1;
}

const reviewListItems = computed(() =>
  buildReviewList({
    changes: reviewSelection.value
      ? filterChangesById(changes.value, reviewSelection.value)
      : changes.value,
    threads: reviewSelection.value ? [] : commentThreads.value,
    filter: reviewSelection.value ? null : filter.value,
    showResolved: showResolved.value,
    fromOfChange,
    fromOfThread,
  }).map((item) => ({ ...item, key: reviewListKey(item) })),
);

const filteredSuggestions = computed(() =>
  reviewSelection.value
    ? filterChangesById(changes.value, reviewSelection.value)
    : visibleItems(changes.value, filter.value),
);
/**
 * Same suggestion rows the selection chip counts. A decision in another chapter updates this
 * without refreshing the lead editor. The chip hides at zero, including a failed load, so the
 * polite region stays empty and the panel's one line is the only message.
 */
const viewScopeLive = computed(() => {
  if (reviewSelection.value) {
    const count = suggestionItems(reviewListItems.value).length;
    return count ? selectedChangesLabel(count) : '';
  }
  const count = filteredSuggestions.value.length;
  const display = filter.value ? labelAuthor(filter.value).name : 'everyone';
  return viewScopeAnnouncement(filter.value, display, count);
});

function marginSelectedKey(): string | null {
  const key = currentKey.value;
  if (!key) return null;
  const parsed = parseBookChangeKey(key);
  const changeKey = parsed?.changeKey ?? key;
  if (isCommentReviewKey(changeKey)) return null;
  if (parsed && props.sectionId && parsed.sectionId !== props.sectionId) return null;
  return parsed?.changeKey ?? key;
}
const visible = computed(() => reviewListItems.value);
const log = new DecisionLog();
watch(
  () => props.decisionRecords,
  (records) => {
    const next = records ?? [];
    if (JSON.stringify(next) === JSON.stringify(log.records())) return;
    log.restore(next);
  },
  { immediate: true },
);

/**
 * Author of every suggestion seen in this section. A decided suggestion's marks are gone by
 * the time its decision is reported, so the lookup cannot use the live list alone.
 */
const suggestionAuthorsById = new Map<string, string>();
function rememberSuggestionAuthors(list: readonly { id: string; author?: string }[]) {
  for (const s of list) if (s.author) suggestionAuthorsById.set(s.id, s.author);
}
function suggestionAuthorForRecords(recs: DecisionRecord[]): string | undefined {
  const last = recs[recs.length - 1];
  if (!last) return undefined;
  return (
    suggestions.value.find((s) => s.id === last.id)?.author ?? suggestionAuthorsById.get(last.id)
  );
}

function refreshReview(e: Editor) {
  review.value = collectReviewItems(e.state.doc);
  const raw = listSuggestions(e.state.doc.toJSON() as DocNode);
  rememberSuggestionAuthors(raw);
  suggestions.value = withOutdatedFlags(
    withSuggestionReasons(raw, props.suggestionReasons),
    outdatedIds.value,
  );
  // Undo/redo of a decision brings a suggestion back or removes it again: keep the log in step.
  if (log.sync(suggestions.value)) {
    const recs = log.records();
    emit('decisions', recs, suggestionAuthorForRecords(recs));
  }
  const i = resolveCurrent(visible.value, currentKey.value, currentIndex);
  currentIndex = i;
  currentKey.value = i >= 0 ? visible.value[i]!.key : null;
  emit('open-suggestions', suggestions.value);
}
function refreshAuthorFilterDecorations() {
  const e = editor.value;
  if (e && !e.isDestroyed) {
    refreshSuggestionColors(e.view);
    refreshAuthorLabels(e.view);
    refreshSuggestionOverlap(e.view);
  }
}
watch(
  () => filter.value,
  () => {
    refreshAuthorFilterDecorations();
    if (editor.value) refreshReview(editor.value);
  },
);
watch(
  () => props.changeIds,
  () => {
    refreshAuthorFilterDecorations();
    if (editor.value && !editor.value.isDestroyed) refreshReview(editor.value);
  },
);
watch(
  () => props.suggestionReasons,
  () => {
    if (editor.value) refreshReview(editor.value);
  },
);

/** First text position of a suggestion, found by (mark type, attrs.id). */
function rangeOf(e: Editor, t: SuggestionTarget): { from: number; to: number } | null {
  let from = -1;
  let to = -1;
  e.state.doc.descendants((n, pos) => {
    if (!n.isText) return true;
    if (n.marks.some((m) => m.type.name === t.kind && String(m.attrs.id) === t.id)) {
      if (from < 0) from = pos;
      to = pos + n.nodeSize;
    }
    return true;
  });
  return from < 0 ? null : { from, to };
}
function scrollSelectionIntoManuscriptColumn(
  e: Editor,
  r: { from: number; to: number },
  opts?: { focusEditor?: boolean },
) {
  const root = continuousScroll?.root.value;
  if (!root || !props.sectionId) {
    if (opts?.focusEditor === false) {
      const tr = e.state.tr.setSelection(TextSelection.create(e.state.doc, r.from, r.to));
      e.view.dispatch(tr);
      return;
    }
    e.chain().setTextSelection(r).scrollIntoView().run();
    return;
  }
  if (opts?.focusEditor === false) {
    const tr = e.state.tr.setSelection(TextSelection.create(e.state.doc, r.from, r.to));
    e.view.dispatch(tr);
  } else {
    e.chain().setTextSelection(r).run();
  }
  void nextTick(() => {
    const dom = e.view.domAtPos(r.from).node;
    const el =
      dom instanceof Element
        ? dom.closest(
            'ins[data-suggestion], del[data-suggestion], span[data-format-change], span.comment-anchor',
          )
        : dom.parentElement?.closest(
            'ins[data-suggestion], del[data-suggestion], span[data-format-change], span.comment-anchor',
          );
    if (el) scrollElementCenterInRoot(root, el, scrollBehavior());
  });
}

function focusReviewRow(key: string) {
  void nextTick(() => {
    const row = document.querySelector<HTMLElement>(`[data-review-row-key="${CSS.escape(key)}"]`);
    row?.focus({ preventScroll: true });
  });
}

function select(key: string) {
  const parsed = parseBookChangeKey(key);
  const changeKey = parsed?.changeKey ?? key;
  const threadId = threadIdFromCommentReviewKey(changeKey);
  if (threadId) {
    currentKey.value = key;
    currentIndex = visible.value.findIndex((v) => v.key === key);
    selectedCommentId.value = threadId;
    focusCommentByThreadId(threadId);
    return;
  }
  if (parsed && continuousNav) {
    currentKey.value = key;
    currentIndex = visible.value.findIndex((v) => v.key === key);
    void continuousNav
      .navigateToChange(key, {
        follow: true,
        suppressSync: true,
        focusEditor: false,
      })
      .then(() => focusReviewRow(key));
    emit('update:reviewFollow', true);
    return;
  }
  const e = editor.value;
  const item = visible.value.find((v) => v.key === key);
  if (!e || !item || item.kind !== 'suggestion') return;
  currentKey.value = key;
  currentIndex = visible.value.indexOf(item);
  const parts = item.change.targets.map((t) => rangeOf(e, t)).filter((r) => !!r);
  if (!parts.length) return;
  const r = {
    from: Math.min(...parts.map((p) => p.from)),
    to: Math.max(...parts.map((p) => p.to)),
  };
  scrollSelectionIntoManuscriptColumn(e, r);
}

function selectLocalChange(
  changeKey: string,
  displayKey?: string,
  opts?: { focusEditor?: boolean },
) {
  if (isCommentReviewKey(changeKey)) {
    const listKey =
      displayKey ?? (props.sectionId ? scopeBookChangeKey(props.sectionId, changeKey) : changeKey);
    currentKey.value = listKey;
    currentIndex = visible.value.findIndex((v) => v.key === listKey);
    selectedCommentId.value = threadIdFromCommentReviewKey(changeKey);
    focusCommentByThreadId(selectedCommentId.value!, opts?.focusEditor === false);
    return;
  }
  const e = editor.value;
  if (!e) return;
  const listKey =
    displayKey ?? (props.sectionId ? scopeBookChangeKey(props.sectionId, changeKey) : changeKey);
  const item =
    visible.value.find((v) => v.key === listKey && v.kind === 'suggestion') ??
    visible.value.find(
      (v) =>
        v.kind === 'suggestion' &&
        (changeKeyMatches(v.key, changeKey) || v.change.id === changeKey),
    ) ??
    changes.value.find((c) => changeKeyMatches(c.key, changeKey) || c.id === changeKey);
  if (!item || !('change' in item)) {
    const fromChanges = changes.value.find(
      (c) => changeKeyMatches(c.key, changeKey) || c.id === changeKey,
    );
    if (!fromChanges) return;
    currentKey.value = listKey;
    currentIndex = visible.value.findIndex((v) => v.key === listKey);
    const parts = fromChanges.targets.map((t) => rangeOf(e, t)).filter((r) => !!r);
    if (!parts.length) return;
    const r = {
      from: Math.min(...parts.map((p) => p.from)),
      to: Math.max(...parts.map((p) => p.to)),
    };
    if (opts?.focusEditor === false) {
      const tr = e.state.tr.setSelection(TextSelection.create(e.state.doc, r.from, r.to));
      e.view.dispatch(tr);
      return;
    }
    e.chain().setTextSelection(r).run();
    return;
  }
  currentKey.value = listKey;
  currentIndex = visible.value.findIndex((v) => v.key === listKey);
  const parts = item.change.targets.map((t) => rangeOf(e, t)).filter((r) => !!r);
  if (!parts.length) return;
  const r = {
    from: Math.min(...parts.map((p) => p.from)),
    to: Math.max(...parts.map((p) => p.to)),
  };
  if (opts?.focusEditor === false) {
    const tr = e.state.tr.setSelection(TextSelection.create(e.state.doc, r.from, r.to));
    e.view.dispatch(tr);
    return;
  }
  e.chain().setTextSelection(r).run();
}

function focusCommentByThreadId(threadId: string, skipEditorFocus = false) {
  const e = editor.value;
  if (!e) return;
  selectedCommentId.value = threadId;
  continuousNav?.beginSuppressSync();
  let from = -1;
  let to = -1;
  e.state.doc.descendants((n, pos) => {
    if (!n.isText) return true;
    if (n.marks.some((m) => m.type.name === 'comment_anchor' && String(m.attrs.id) === threadId)) {
      if (from < 0) from = pos;
      to = pos + n.nodeSize;
    }
    return true;
  });
  if (from < 0) return;
  scrollSelectionIntoManuscriptColumn(
    e,
    { from, to },
    skipEditorFocus ? { focusEditor: false } : undefined,
  );
  const rowKey = props.sectionId
    ? scopeBookChangeKey(props.sectionId, commentReviewKey(threadId))
    : commentReviewKey(threadId);
  void nextTick(() => {
    refreshCommentAnchorDecorations();
    if (!reviewComposerHasFocus()) focusReviewRow(rowKey);
  });
}

function move(dir: 1 | -1) {
  const list = visible.value;
  const i = step(
    list.length,
    list.findIndex((v) => v.key === currentKey.value),
    dir,
  );
  if (i >= 0) select(list[i]!.key);
}
/** Human-only: runs through the trusted review transaction on the live editor. */
function decide(targets: SuggestionTarget[], decision: Decision) {
  const e = editor.value;
  if (!e || !targets.length || !e.isEditable) return;
  const keys = new Set(targets.map(keyOf));
  const decided = suggestions.value.filter((s) => keys.has(keyOf(s)));
  const effects = applyHumanReviewDecision(e.view, { targets, decision });
  if (!effects.applied) return;
  const decidedAt = new Date().toISOString();
  const status = decision === 'accept' ? 'accepted' : 'rejected';
  log.record(
    decided.map((s) => ({ kind: s.kind, id: s.id, status, decidedAt, decidedBy: 'author' })),
  );
  void persistOutdatedAfterAccept(props.manuscriptId, props.sectionId, effects.outdated).catch(
    (err) => console.error('Outdated suggestion index update failed', err),
  );
  if (effects.outdated.length) {
    const next = new Set(outdatedIds.value);
    for (const t of effects.outdated) next.add(t.id);
    outdatedIds.value = next;
  }
  refreshReview(e);
  {
    const recs = log.records();
    emit('decisions', recs, suggestionAuthorForRecords(recs));
  }
  const key = currentKey.value;
  if (!key) return;
  if (continuousNav) {
    void continuousNav.navigateToChange(key, {
      follow: false,
      suppressSync: true,
      focusEditor: false,
    });
  } else {
    const parsed = parseBookChangeKey(key);
    const localKey = parsed?.changeKey ?? key;
    selectLocalChange(localKey, key, { focusEditor: false });
  }
}
const targetOf = (key: string | null) => {
  if (!key) return [];
  const parsed = parseBookChangeKey(key);
  const local = parsed?.changeKey ?? key;
  return changes.value.find((c) => c.key === key || c.key === local)?.targets ?? [];
};
/** A key from another mounted section is decided there, the same way a card's Accept is. */
function decideInOwningSection(key: string, decision: Decision): boolean {
  const parsed = parseBookChangeKey(key);
  if (!parsed || !continuousNav || parsed.sectionId === props.sectionId) return false;
  continuousNav.decideInSection(parsed.sectionId, parsed.changeKey, decision);
  return true;
}
const decideCurrent = (d: Decision) => {
  const key = currentKey.value;
  if (!key) return;
  const ck = parseBookChangeKey(key)?.changeKey ?? key;
  if (isCommentReviewKey(ck)) return;
  if (decideInOwningSection(key, d)) return;
  decide(targetOf(key), d);
};
const decideOne = (key: string, d: Decision) => {
  if (decideInOwningSection(key, d)) return;
  currentKey.value = key;
  currentIndex = visible.value.findIndex((v) => v.key === key);
  decide(targetOf(key), d);
};

function decideLocalChange(changeKey: string, decision: Decision) {
  const scoped = props.sectionId ? scopeBookChangeKey(props.sectionId, changeKey) : changeKey;
  currentKey.value = scoped;
  currentIndex = visible.value.findIndex((v) => v.key === scoped);
  decide(targetOf(scoped), decision);
}
/** Bulk decision over the change keys locked when the confirmation opened. */
const decideVisible = (d: Decision, keys: readonly string[]) => {
  const local: string[] = [];
  for (const key of keys) {
    if (!decideInOwningSection(key, d)) local.push(key);
  }
  if (local.length) {
    decide(
      local.flatMap((k) => targetOf(k)),
      d,
    );
  }
};

function overlapEntries(cluster: OverlapCluster): OverlapEntry[] {
  const keys = new Set(cluster.spans.map((s) => keyOf(s)));
  return groupChanges(suggestions.value.filter((s) => keys.has(keyOf(s)))).map((c) => ({
    targets: c.targets,
    author: c.author,
    del: c.del,
    ins: c.ins,
    format: c.format?.label,
    changeType: changeTypeLabel(c),
    ts: suggestions.value.find((s) => s.id === c.id)?.ts ?? '',
  }));
}

function dismissOne(key: string) {
  const targets = targetOf(key);
  const e = editor.value;
  if (!e || !targets.length || !e.isEditable) return;
  if (!dismissOutdatedOnView(e.view, targets)) return;
  void persistDismissOutdated(props.manuscriptId, props.sectionId, targets).catch((err) =>
    console.error('Dismiss outdated failed', err),
  );
  const next = new Set(outdatedIds.value);
  for (const t of targets) next.delete(t.id);
  outdatedIds.value = next;
  refreshReview(e);
}

function onOverlapDecide(targets: OverlapEntry['targets'], decision: Decision) {
  const restore = overlapPopover.value?.restoreFocus;
  overlapPopover.value = null;
  decide(targets, decision);
  restore?.();
}

function onSelectView(author: string | null) {
  filter.value = selectAuthorView(filter.value, author);
  if (editor.value) refreshReview(editor.value);
}

/**
 * Track changes is book-wide and owned by the lead editor. Another section's page is still the
 * manuscript; find fields and other inputs are not.
 */
function trackChangesFieldBlocks(target: EventTarget | null, editorRoot: Element | null): boolean {
  if (!inForeignInput(target, editorRoot)) return false;
  return !(target instanceof Element && target.closest('.tiptap'));
}

function onKeydown(ev: KeyboardEvent) {
  if (shortcutsOpen.value) return;
  if (isTrackChangesChord(ev)) {
    // Every section mounts a listener. Only the lead (the toolbar owner) may toggle.
    if (props.sliceMode) return;
    if (trackChangesFieldBlocks(ev.target, editor.value?.view.dom ?? null)) return;
    ev.preventDefault();
    if (ev.repeat) return;
    toggleTrackChanges();
    return;
  }
  if (
    chapterSplitShortcut(ev) &&
    props.chapterOpsEnabled &&
    !props.sliceMode &&
    !inForeignInput(ev.target, editor.value?.view.dom ?? null)
  ) {
    const reason = liveSplitDisabled();
    if (!reason) {
      ev.preventDefault();
      openSplitPopover();
      return;
    }
    ev.preventDefault();
    flashSplitShortcutStatus(reason);
  }
  const cycle = reviewViewCycleFor(ev);
  if (
    cycle &&
    reviewOpen.value &&
    !collapsed.value &&
    !focusMode.value &&
    !inForeignInput(ev.target, editor.value?.view.dom ?? null)
  ) {
    ev.preventDefault();
    // A review link owns the page until Clear. Cycling authors would announce a
    // new scope and repaint marks the list is no longer using.
    if (reviewSelection.value) return;
    filter.value = cycleAuthorView(authorsOf(changes.value), filter.value, cycle);
    return;
  }
  const action = reviewActionFor(ev);
  if (!action) return;
  if (action !== 'toggle') {
    // Only while the panel is open and focus is not in some other text field.
    // Same visibility conditions as the panel itself: hidden in focus mode too.
    if (!reviewOpen.value || collapsed.value || focusMode.value) return;
    if (inForeignInput(ev.target, editor.value?.view.dom ?? null)) return;
  }
  ev.preventDefault();
  if (action === 'toggle') {
    if (props.rightDockManaged) emit('toggle-right-dock');
    else if (reviewOpen.value) collapsed.value = !collapsed.value;
  } else if (action === 'next') move(1);
  else if (action === 'prev') move(-1);
  else decideCurrent(action === 'accept' ? 'accept' : 'reject');
}
onMounted(() => window.addEventListener('keydown', onKeydown, true));
function onSpellPrefs() {
  spellPrefs.value = loadSpellPrefs();
  const e = editor.value;
  if (e && !e.isDestroyed) refreshSpellcheck(e);
}
onMounted(() => window.addEventListener('swarmdraft-spell-prefs', onSpellPrefs));

/* #92: report the desk's width and whether the review panel shows, so the parent can close the
   outline while the page would drop below its minimum width. */
const deskEl = shallowRef<HTMLElement | null>(null);
const deskWidth = shallowRef(0);
const deskLeft = shallowRef(0);
const hostMounted = ref(false);
const marginNotesShown = computed(
  () => !focusMode.value && !props.notesHidden && marginChanges.value.length > 0,
);
const marginEl = shallowRef<HTMLElement | null>(null);
const marginNoteHeights = ref<Record<string, number>>({});
const marginLayouts = shallowRef<MarginNoteLayout[]>([]);
const marginLayoutByKey = computed(
  () => new Map(marginLayouts.value.map((layout) => [layout.key, layout])),
);
let marginLayoutRaf = 0;
let marginMeasureTimer: ReturnType<typeof setTimeout> | undefined;

function scheduleMeasureMarginNotes() {
  clearTimeout(marginMeasureTimer);
  marginMeasureTimer = setTimeout(() => measureMarginNotes(), 0);
}

function anchorFromForChange(e: Editor, change: ReviewChange): number | null {
  const parts = change.targets.map((t) => rangeOf(e, t)).filter((r) => !!r);
  if (!parts.length) return null;
  return Math.min(...parts.map((p) => p!.from));
}

function measureMarginNotes() {
  if (!hostMounted.value) return;
  cancelAnimationFrame(marginLayoutRaf);
  marginLayoutRaf = requestAnimationFrame(() => {
    if (!hostMounted.value) return;
    const e = editor.value;
    const margin = marginEl.value;
    if (!e || e.isDestroyed || !margin || !marginNotesShown.value) {
      marginLayouts.value = [];
      return;
    }
    let coordsAtPos: typeof e.view.coordsAtPos;
    try {
      coordsAtPos = e.view.coordsAtPos.bind(e.view);
    } catch {
      marginLayouts.value = [];
      return;
    }
    const marginTop = margin.getBoundingClientRect().top;
    const measures = marginChanges.value
      .map((c) => {
        const from = anchorFromForChange(e, c);
        const height = marginNoteHeights.value[c.key] ?? 48;
        if (from == null) return null;
        const coords = coordsAtPos(from);
        return { key: c.key, idealTop: coords.top - marginTop, height };
      })
      .filter((m): m is NonNullable<typeof m> => m != null);
    if (!measures.length) {
      marginLayouts.value = [];
      return;
    }
    const stacked = stackMarginNoteTops(measures, marginSelectedKey());
    marginLayouts.value = clampSelectedMarginTop(
      stacked,
      marginSelectedKey(),
      marginNoteHeights.value,
      margin.clientHeight,
    );
  });
}

function marginNoteStyle(key: string): Record<string, string> {
  const layout = marginLayoutByKey.value.get(key);
  const change = marginChanges.value.find((c) => c.key === key);
  const style: Record<string, string> = {};
  if (layout) style.top = `${layout.top}px`;
  if (change) style['--ct-suggester'] = collabColor(change.author);
  return style;
}

function bindMarginNoteEl(key: string, el: Element | null) {
  if (!(el instanceof HTMLElement)) return;
  void nextTick(() => {
    if (!el.isConnected) return;
    const h = el.offsetHeight;
    const prev = marginNoteHeights.value[key] ?? 0;
    if (Math.abs(h - prev) < 2) return;
    marginNoteHeights.value = { ...marginNoteHeights.value, [key]: h };
    scheduleMeasureMarginNotes();
  });
}

watch([marginChanges, currentKey, zoom, marginNotesShown], () => scheduleMeasureMarginNotes(), {
  deep: true,
});
watch(deskWidth, () => scheduleMeasureMarginNotes());

function onDeskScroll() {
  measureMarginNotes();
}
/** #96: page under 440px in the forced state, so it gets the narrower inner padding. */
const pageNarrow = computed(() =>
  forcedPageNarrow(
    !!props.outlineForced && !focusMode.value,
    deskWidth.value,
    marginNotesShown.value,
  ),
);
const layout = computed<EditorLayout>(() => ({
  reviewShown:
    reviewOpen.value &&
    (props.rightDockManaged ? dockOpen.value : !collapsed.value) &&
    !focusMode.value,
  deskWidth: deskWidth.value,
  marginNotes: marginNotesShown.value,
  deskLeft: deskLeft.value,
  focusMode: focusMode.value,
}));
watch(layout, (l) => emit('layout', l), { immediate: true });
let deskObserver: ResizeObserver | null = null;
onMounted(() => {
  hostMounted.value = true;
  deskEl.value?.addEventListener('scroll', onDeskScroll, { passive: true });
  if (!deskEl.value || typeof ResizeObserver === 'undefined') return;
  deskObserver = new ResizeObserver(() => {
    const nextW = deskEl.value?.clientWidth ?? 0;
    const nextL = deskEl.value?.getBoundingClientRect().left ?? 0;
    if (nextW === deskWidth.value && nextL === deskLeft.value) return;
    deskWidth.value = nextW;
    deskLeft.value = nextL;
    scheduleMeasureMarginNotes();
  });
  deskObserver.observe(deskEl.value);
  void nextTick(measureMarginNotes);
  if (import.meta.env.DEV && props.initialContextMenu) {
    void nextTick(() => {
      menuAt.value = { x: 420, y: 280 };
    });
  }
});
onBeforeUnmount(() => {
  hostMounted.value = false;
  deskEl.value?.removeEventListener('scroll', onDeskScroll);
  deskObserver?.disconnect();
  cancelAnimationFrame(marginLayoutRaf);
  clearTimeout(marginMeasureTimer);
});

/** Status bar counts (RAD-256), recounted off the typing path. */
const chapterWords = shallowRef<number>();
const selectionWords = shallowRef(0);
let countTimer: ReturnType<typeof setTimeout> | undefined;
const countChapter = (e: Editor) =>
  !props.chapterDocs?.length &&
  (chapterWords.value = countWords(e.state.doc.textBetween(0, e.state.doc.content.size, ' ', ' ')));
function scheduleCount(e: Editor) {
  if (props.chapterDocs?.length) return; // counted from the chapter's docs instead
  clearTimeout(countTimer);
  countTimer = setTimeout(() => countChapter(e), 250);
}
function countSelection(e: Editor) {
  const { from, to, empty } = e.state.selection;
  selectionWords.value = empty ? 0 : countWords(e.state.doc.textBetween(from, to, ' ', ' '));
}
function wordsBeforeCaretInDoc(e: Editor): number {
  const { from } = e.state.selection;
  return countWords(e.state.doc.textBetween(0, from, ' ', ' '));
}
function reportCaretWords(e: Editor) {
  const n = wordsBeforeCaretInDoc(e);
  emit('caret-words', n);
}
let caretPlaced = false;
function noteCaretPlaced() {
  if (caretPlaced || props.sliceMode) return;
  caretPlaced = true;
  emit('caret-placed');
}
function wordsBeforeClientY(clientY: number): number {
  const e = editor.value;
  if (!e || e.isDestroyed || props.sliceMode) return 0;
  const page = e.view.dom.closest('.page') as HTMLElement | null;
  const rect = (page ?? e.view.dom).getBoundingClientRect();
  const coords = e.view.posAtCoords({ left: rect.left + rect.width / 2, top: clientY });
  if (!coords) return 0;
  return countWords(e.state.doc.textBetween(0, coords.pos, ' ', ' '));
}
const bookWords = shallowRef<number>();
let stopBook = () => {};
let stopChapter = () => {};
watch(
  () => props.chapterDocs,
  (docs, prev) => {
    // The parent may pass a fresh array each render; only resubscribe when the docs change.
    if (prev && docs && prev.length === docs.length && prev.every((d, i) => d === docs[i])) return;
    stopChapter();
    stopChapter = () => {};
    if (docs?.length)
      stopChapter = watchBookWords(
        docs.map((d) => toRaw(d)),
        (n) => (chapterWords.value = n),
      );
  },
  { immediate: true },
);
watch(
  () => props.bookDocs,
  (docs, prev) => {
    // A fresh array each render; resubscribe only when a section was added or removed, which
    // also drops the observers (and cached counts) of deleted docs.
    if (prev && docs && prev.length === docs.length && prev.every((d, i) => d === docs[i])) return;
    stopBook();
    bookWords.value = undefined;
    if (docs)
      stopBook = watchBookWords(
        docs.map((d) => toRaw(d)),
        (n) => (bookWords.value = n),
      );
  },
  { immediate: true },
);

const isHeading = (n: PMNode) => n.type.name === 'heading' || n.attrs.style === 'heading';

/** Start of the first body text (not a heading or scene break), or -1 when there is none. */
function firstBodyPos(doc: PMNode): number {
  let target = -1;
  doc.descendants((node, pos) => {
    if (target >= 0) return false;
    if (!node.isTextblock) return true;
    if (!isHeading(node) && node.type.name !== 'scene_break') target = pos + 1;
    return false;
  });
  return target;
}

/**
 * Put the cursor at the start of the first body text, not in the chapter heading, so typing
 * right after opening goes into the prose. Only while the cursor is still at the very start
 * (the author has not moved it), unless `force`; returns whether it moved.
 */
function placeCursorInBody(e: Editor, force = false): boolean {
  const { doc, selection } = e.state;
  if (!force && (!selection.empty || selection.from > 1)) return false;
  const target = firstBodyPos(doc);
  if (target < 0 || (selection.empty && target === selection.from)) return false;
  e.view.dispatch(e.state.tr.setSelection(Selection.near(doc.resolve(target))));
  return true;
}

/**
 * Outline click (#36): focus the editor with the cursor at the start of the first body
 * paragraph. A section with no body (only its heading) gets the cursor at the end of the
 * heading. Only the selection moves: the doc and the undo history are never changed.
 */
function landInBody(e: Editor) {
  if (e.isDestroyed) return;
  const { doc } = e.state;
  let pos = firstBodyPos(doc);
  if (pos < 0) {
    doc.descendants((node, p) => {
      if (pos >= 0) return false;
      if (!node.isTextblock) return true;
      if (isHeading(node)) pos = p + 1 + node.content.size;
      return false;
    });
  }
  const sel = pos >= 0 ? Selection.near(doc.resolve(pos)) : Selection.atStart(doc);
  if (!sel.eq(e.state.selection))
    e.view.dispatch(e.state.tr.setSelection(sel).setMeta('addToHistory', false));
  (e.view.dom as HTMLElement).focus({ preventScroll: true });
}

/** Set by `focusBody` before the editor exists; applied once it is created. */
let focusPending = false;
let focusTimer: ReturnType<typeof setTimeout> | undefined;
/** Focus the editor at the start of the section's body (see `landInBody`). */
function revealBlock(blockIndex: number): HTMLElement | null {
  const e = editor.value;
  if (!e || e.isDestroyed) return null;
  const doc = e.state.doc;
  if (blockIndex < 0 || blockIndex >= doc.childCount) return null;
  let before = 0;
  for (let i = 0; i < blockIndex; i++) before += doc.child(i).nodeSize;
  const inside = Math.min(before + 1, doc.content.size);
  const sel = TextSelection.create(doc, inside);
  if (!sel.eq(e.state.selection)) {
    e.view.dispatch(e.state.tr.setSelection(sel).setMeta('addToHistory', false));
  }
  const dom = e.view.nodeDOM(before);
  return dom instanceof HTMLElement ? dom : null;
}
function focusBody() {
  const e = editor.value;
  if (!e) {
    focusPending = true;
    return;
  }
  focusPending = false;
  landInBody(e);
  // A bound doc may render its content just after create; land again once it has.
  clearTimeout(focusTimer);
  focusTimer = setTimeout(() => landInBody(e));
}
function reportLoadError() {
  emit('load-error', loadError.value);
}
function setZoom(next: number) {
  zoom.value = clampZoom(next);
}

/** Short book excerpt for optional feedback attachment (#208). */
function feedbackExcerpt(): string {
  const e = editor.value;
  if (!e || e.isDestroyed) return '';
  const { from, to, empty } = e.state.selection;
  const doc = e.state.doc;
  const text = empty
    ? doc.textBetween(Math.max(0, from - 400), Math.min(doc.content.size, from + 400), '\n', '\n')
    : doc.textBetween(from, to, '\n', '\n');
  return text.trim().slice(0, 2000);
}

defineExpose({
  focusBody,
  revealBlock,
  reportLoadError,
  setZoom,
  wordsBeforeClientY,
  selectLocalChange,
  decideLocalChange,
  editorReady: () => !!editor.value && !editor.value.isDestroyed,
  feedbackExcerpt,
});

/** Author filter, unless a review link is choosing ids. Selection then hides the other marks. */
function suggestionAuthorVisible(author: string): boolean {
  if (reviewSelection.value) return true;
  return authorVisibleInFilter(filter.value, author);
}
function suggestionIdVisible(id: string): boolean {
  const selected = reviewSelection.value;
  if (!selected) return true;
  return selected.includes(id);
}

/** Set when the content does not fit the schema; the editor is then read-only and never emits. */
const loadError = shallowRef<string>('');
// Shown in an always-mounted assertive region one frame after it is set (#79).
const shownLoadError = useDeferredValue(loadError);
watch(loadError, (message) => emit('load-error', message), { immediate: true });
onBeforeUnmount(() => emit('load-error', ''));
/** Retry of the opening cursor placement; cleared when the editor closes. */
let cursorTimer: ReturnType<typeof setTimeout> | undefined;
const options: Partial<EditorOptions> = {
  extensions: [
    HumanTrackChanges.configure({
      active: () => tracking.value,
      author: () => writerProfile.value.name,
    }),
    FormatTrackChanges.configure({
      active: () => tracking.value,
      author: () => writerProfile.value.name,
    }),
    AuthorLabels.configure({
      label: authorLabel,
      authorVisible: suggestionAuthorVisible,
      suggestionVisible: suggestionIdVisible,
    }),
    AuthorSuggestionColors.configure({
      colorFor: collabColor,
      authorVisible: suggestionAuthorVisible,
      suggestionVisible: suggestionIdVisible,
    }),
    SuggestionOverlap.configure({
      filterAuthor: () => (reviewSelection.value ? null : filter.value),
      authorVisible: suggestionAuthorVisible,
      suggestionVisible: suggestionIdVisible,
      handlers: () => ({
        labelAuthor: (author) => labelAuthor(author).name,
        onGutterClick: (author) => {
          filter.value = selectAuthorView(filter.value, author);
          refreshAuthorFilterDecorations();
          if (editor.value) refreshReview(editor.value);
        },
        onOverlapClick: (cluster, anchor) => {
          overlapPopover.value = {
            cluster,
            x: anchor.x,
            y: anchor.y + 4,
            restoreFocus: () => focusOverlapCluster(cluster),
          };
        },
      }),
    }),
    CommentAnchorUi.configure({
      uiState: () => ({
        selectedId: selectedCommentId.value,
        hoverId: hoveredCommentId.value,
      }),
    }),
    FindHighlight,
    Spellcheck.configure({
      enabled: () => spellcheckEnabled(spellPrefs.value),
      checkSpelling: () => spellPrefs.value.spelling,
      checkGrammar: () => spellPrefs.value.grammar,
      lint: (text) => lintBlockText(props.manuscriptId, text),
    }),
  ],
  editorProps: {
    handleDOMEvents: {
      mousedown: () => {
        noteCaretPlaced();
        return false;
      },
      keydown: (_view, event: KeyboardEvent) => {
        if (!event.metaKey && !event.ctrlKey && !event.altKey) noteCaretPlaced();
        return false;
      },
    },
  },
  onContentError: ({ error }) => {
    const raw = String((error as Error & { cause?: unknown }).cause ?? error.message);
    // Technical detail is for logs only; the banner shows SECTION_LOAD_ERROR_COPY (#89).
    console.warn('section content failed to load:', raw);
    loadError.value = raw;
  },
  onCreate: ({ editor }) => {
    refreshReview(editor);
    void nextTick(() => {
      refreshCommentAnchorDecorations();
      measureMarginNotes();
    });
    countChapter(editor);
    reportCaretWords(editor);
    // A bound doc may render its content just after create; try again once it has.
    if (!placeCursorInBody(editor))
      cursorTimer = setTimeout(() => !editor.isDestroyed && placeCursorInBody(editor));
    if (focusPending) setTimeout(focusBody);
  },
  onSelectionUpdate: ({ editor }) => {
    selectionEpoch.value += 1;
    countSelection(editor);
    reportCaretWords(editor);
  },
  onUpdate: ({ editor }) => {
    refreshReview(editor);
    scheduleCount(editor);
    scheduleMeasureMarginNotes();
    if (loadError.value) return;
    emit('change', editor.getJSON());
  },
};
// Bind to the raw Y.Doc. A prop can arrive as a Vue reactive proxy (e.g. when the parent's props
// are reactive), and y-sync then registers its observers through the proxy: Yjs reports remote
// changes on the raw types, the identity checks miss, and the view never updates.
const editor = useEditor(
  props.doc
    ? collaborativeEditorOptions(toRaw(props.doc), options)
    : manuscriptEditorOptions({ ...options, content: props.content }),
);
watch(editor, (e) => {
  if (e) {
    refreshReview(e);
    countChapter(e);
    reportCaretWords(e);
    refreshSuggestionColors(e.view);
  }
});
watch(
  () =>
    [
      bookWords.value,
      chapterWords.value,
      selectionWords.value,
      tracking.value,
      zoom.value,
      editor.value,
      props.sliceMode,
      props.bookDocs,
    ] as const,
  () => {
    if (!appFooterEditor || props.sliceMode || !props.bookDocs?.length) return;
    const e = editor.value;
    const next: typeof appFooterEditor.value = {
      wordCount: bookWords.value ?? chapterWords.value,
      selectionWords: selectionWords.value || undefined,
      trackChanges: tracking.value,
      zoom: zoom.value,
      wordsBeforeInDoc: e && !e.isDestroyed ? wordsBeforeCaretInDoc(e) : 0,
    };
    const cur = appFooterEditor.value;
    if (
      cur.wordCount === next.wordCount &&
      cur.selectionWords === next.selectionWords &&
      cur.trackChanges === next.trackChanges &&
      cur.zoom === next.zoom &&
      cur.wordsBeforeInDoc === next.wordsBeforeInDoc
    )
      return;
    appFooterEditor.value = next;
  },
  { flush: 'post' },
);
watch(
  writerProfile,
  () => {
    const e = editor.value;
    if (e && !e.isDestroyed) refreshSuggestionColors(e.view);
  },
  { deep: true },
);
watch(
  [editor, () => props.readonly || !!loadError.value],
  ([e, ro]) => {
    if (e && e.isEditable === !!ro) e.setEditable(!ro);
  },
  { immediate: true },
);
// A renamed or removed agent relabels the marks' hover text without touching content.
watch(agentDirectory, () => {
  const e = editor.value;
  if (e && !e.isDestroyed) {
    refreshAuthorLabels(e.view);
    refreshSuggestionColors(e.view);
  }
});
onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKeydown, true);
  window.removeEventListener('swarmdraft-spell-prefs', onSpellPrefs);
  if (focusMode.value && !props.sliceMode) emit('focus-mode', false);
  clearTimeout(countTimer);
  stopBook();
  stopChapter();
  clearTimeout(cursorTimer);
  clearTimeout(focusTimer);
  editor.value?.destroy();
});
</script>

<template>
  <div
    ref="root"
    class="manuscript-editor"
    :class="{ 'focus-mode': focusMode, 'manuscript-editor--slice': sliceMode }"
    :data-focus-mode="focusMode || undefined"
    @keydown="onShellKey"
  >
    <p class="visually-hidden" role="status" aria-live="polite" data-test="focus-mode-live">
      {{ focusModeLive }}
    </p>
    <div v-if="!externalLoadError" role="alert" aria-live="assertive" data-test="load-error-region">
      <p v-if="shownLoadError" class="load-error" data-test="load-error">
        {{ SECTION_LOAD_ERROR_COPY }}
        <button type="button" class="sh-btn" data-test="reload" @click="emit('reload')">
          Reload section
        </button>
      </p>
    </div>
    <!-- #84: the toolbar moves to the parent's full-width row; its own keydown keeps the editor
         shortcuts (Ctrl+F, Ctrl+/) working from toolbar focus, since teleported DOM no longer
         sits inside .manuscript-editor. -->
    <Teleport :to="props.toolbarTarget" :disabled="!props.toolbarTarget" defer>
      <div
        v-if="editor && !focusMode && (props.toolbarTarget || !sliceMode)"
        class="toolbar-host"
        data-test="toolbar-host"
        @keydown="props.toolbarTarget ? onShellKey($event) : undefined"
      >
        <EditorToolbar
          v-if="editor && !focusMode"
          :editor="editor"
          :review-open="reviewOpen"
          :unseen-bot-comments="props.unseenBotComments ?? 0"
          :navigator-open="props.navigatorOpen"
          :navigator-controls="props.navigatorControls ?? 'chapter-navigator'"
          :read-only-reason="
            loadError ? 'document failed to load' : props.readOnlyReason || undefined
          "
          :find-enabled="true"
          :draft-label="props.draftLabel ?? 'Untitled draft'"
          :current-draft-id="props.currentDraftId"
          :draft-rows="props.draftRows"
          :manuscript-id="props.manuscriptId"
          :book-title="props.chapterTitle"
          :tracking="tracking"
          @toggle-navigator="emit('toggle-navigator')"
          @toggle-review="onToggleReviewFromToolbar"
          @toggle-track="toggleTrackChanges"
          @open-settings="emit('open-settings')"
          @open-agents="emit('open-agents')"
          @draft-new="emit('draft-new')"
          @draft-import="emit('draft-import')"
          @draft-select="emit('draft-select', $event)"
          @draft-menu-open="emit('draft-menu-open')"
          @find="findOpen = true"
        >
          <template #menu>
            <button
              type="button"
              class="sh-tbtn sh-icon"
              data-test="shortcuts-open"
              aria-label="Keyboard shortcuts"
              :title="`Keyboard shortcuts (${MANUSCRIPT_SHORTCUTS.shortcutsSheet})`"
              :aria-keyshortcuts="ariaKeyshortcuts(MANUSCRIPT_SHORTCUTS.shortcutsSheet)"
              @click="shortcutsOpen = true"
            >
              ?
            </button>
            <button
              type="button"
              class="sh-tbtn"
              data-test="focus-mode"
              :title="`Focus mode (${MANUSCRIPT_SHORTCUTS.focusMode})`"
              :aria-keyshortcuts="ariaKeyshortcuts(MANUSCRIPT_SHORTCUTS.focusMode)"
              @click="focusMode = true"
            >
              Focus
            </button>
          </template>
        </EditorToolbar>
      </div>
    </Teleport>
    <div
      v-if="historyCompareBanner"
      class="history-compare-banner"
      data-test="history-compare-banner"
      role="status"
    >
      <span>{{ historyCompareBanner }}</span>
      <button
        type="button"
        class="sh-btn sh-btn--secondary sh-btn--sm"
        data-test="history-compare-close"
        @click="closeHistoryCompare"
      >
        Close compare
      </button>
    </div>
    <div class="body" :class="{ 'no-review': !reviewOpen || focusMode || !!reviewTarget }">
      <!-- Auto margins (not justify-center) keep a zoomed page that is wider than the desk
           reachable: it centers when it fits and scrolls from its left edge when it does not. -->
      <div
        ref="deskEl"
        class="desk relative flex min-w-0 overflow-auto bg-bg"
        :class="{ 'desk--outline-forced': outlineForced }"
        data-test="desk"
      >
        <FindPanel
          v-if="findOpen && !sliceMode"
          :editor="editor"
          :focus-replace="findFocusReplace"
          :initial-query="evidenceFindQuery"
          @close="closeFind"
        />
        <div v-if="namePromptOpen && !sliceMode" class="me-track-prompt" data-test="track-prompt">
          <NamePrompt
            :name="writerProfile.name"
            :color-name="profileColorName"
            :color="swatchVar(writerProfile.color)"
            :used-computer-name="trackSeedFromComputer"
            :return-focus="trackToggleEl() ?? undefined"
            @ok="dismissNamePrompt"
            @close="dismissNamePrompt"
            @change="onNamePromptChange"
          />
        </div>
        <div
          v-if="nameColorPromptOpen && !sliceMode"
          class="me-track-prompt me-track-prompt--wide"
          data-test="track-name-color"
        >
          <NameColorSection :storage="prefStore()" @close="onNameColorPromptClose" />
        </div>
        <div
          :class="{ 'page-sheet--narrow': pageNarrow }"
          class="page-sheet box-border mx-auto mt-8 mb-8 h-fit min-h-216 flex-none bg-paper p-18 text-text shadow-2"
          data-test="page"
          :style="{ zoom: zoom / 100 }"
        >
          <p v-if="chapterLabel" class="chapter-label" data-test="chapter-label" aria-hidden="true">
            {{ chapterLabel }}
          </p>
          <p
            v-if="splitChapterHint"
            class="chapter-split-hint"
            data-test="split-chapter-hint"
            role="status"
          >
            Place the cursor where the new chapter should start, then choose Split chapter here.
          </p>
          <p
            v-if="splitDisabledReason?.includes('Resolve')"
            class="chapter-split-blocked"
            data-test="split-chapter-blocked"
            role="status"
          >
            Resolve the change at this spot first.
            <button
              type="button"
              class="sh-btn sh-btn--link"
              data-test="split-jump-review"
              @click="jumpToReviewAtSplit"
            >
              Jump to change
            </button>
          </p>
          <p
            v-if="splitShortcutStatus"
            class="chapter-split-blocked"
            data-test="split-chapter-shortcut-status"
            role="status"
          >
            {{ splitShortcutStatus }}
          </p>
          <div
            v-if="showHistoryCompareBody"
            class="page history-compare-body"
            data-test="history-compare-body"
            aria-readonly="true"
          >
            <template v-for="(seg, index) in historyCompareSegments" :key="index">
              <span v-if="seg.kind === 'add'" class="history-compare-insert">{{ seg.text }} </span>
              <span v-else-if="seg.kind === 'remove'" class="history-compare-delete"
                >{{ seg.text }}
              </span>
              <span v-else-if="seg.text.includes('\n')">{{ seg.text }}</span>
              <span v-else>{{ seg.text }} </span>
            </template>
          </div>
          <EditorContent
            v-else
            :editor="editor"
            class="page"
            spellcheck="false"
            @contextmenu.prevent="openMenu"
          />
        </div>
        <!-- Margin notes (wp1): suggestion callouts beside the page, read-only. -->
        <div
          v-if="marginNotesShown"
          ref="marginEl"
          class="sh-margin"
          data-test="margin-notes"
          aria-label="Suggestion notes"
        >
          <div
            v-for="c in marginChanges"
            :key="`m-${c.key}`"
            :ref="(el) => bindMarginNoteEl(c.key, el as Element | null)"
            class="sh-callout"
            :class="{
              'sh-callout--selected': c.key === marginSelectedKey(),
              'sh-callout--nudged': marginLayoutByKey.get(c.key)?.nudged,
            }"
            :style="marginNoteStyle(c.key)"
            data-test="margin-note"
            :data-change-key="c.key"
          >
            <b
              ><bdi dir="auto">{{ c.author ? labelAuthor(c.author).name : 'Suggestion' }}</bdi></b
            >
            Suggested, not applied. Review to accept.
          </div>
        </div>
      </div>
      <Teleport
        :to="reviewTarget || 'body'"
        :disabled="!reviewTarget || sliceMode || !reviewOpen || focusMode"
        defer
      >
        <RightDock
          v-if="reviewOpen && !focusMode && !sliceMode && rightDockManaged"
          :open="dockOpen"
          :tab="dockTab"
          :review-badge="reviewBadgeCount"
          :collapsed="!dockOpen"
          controls-id="right-dock-panel"
          data-test="review"
          class="review right-dock-host"
          @update:tab="emit('update:rightDockTab', $event)"
          @toggle-open="onDockToggleOpen"
        >
          <template #review>
            <ReviewPanel
              :items="suggestions"
              :list-items="reviewListItems"
              :suggestion-count="filteredSuggestions.length"
              :show-resolved="showResolved"
              :book-changes="reviewTarget ? changes : undefined"
              :chapter-groups="reviewTarget ? bookChapterGroups : undefined"
              :active-scroll-key="reviewTarget ? reviewActiveScrollKey : undefined"
              :follow="reviewTarget ? (reviewFollow ?? true) : true"
              :load-failed="!!loadError"
              :filter="filter"
              :change-ids="changeIds ?? null"
              :current-key="currentKey"
              :collapsed="false"
              :busy="!editor?.isEditable"
              :labels="labelAuthor"
              @select="select"
              @prev="move(-1)"
              @next="move(1)"
              @decide-one="decideOne"
              @decide-visible="decideVisible"
              @toggle-collapsed="onDockToggleOpen"
              @select-view="onSelectView"
              @clear-change-ids="emit('clear-change-ids')"
              @dismiss-one="dismissOne"
              @update:follow="emit('update:reviewFollow', $event)"
              @update:show-resolved="showResolved = $event"
              @comment-reply="(id, body) => emit('comment-reply', id, body)"
              @comment-resolve="(id, r) => emit('comment-resolve', id, r)"
            />
            <div class="visually-hidden" aria-live="polite" data-test="view-scope-live">
              {{ viewScopeLive }}
            </div>
          </template>
          <template #history>
            <HistoryPanel
              ref="historyPanel"
              :active="dockTab === 'history' && dockOpen"
              :manuscript-id="manuscriptId ?? null"
              :word-count="historyWordCount"
              :activity-version="historyActivityVersion"
              :save="historySave"
              :pending-review-count="historyPendingReview"
              :author-label="historyAuthorLabel"
              :expanded-bot-row-id="historyExpandedBotRowId"
              :before-restore="beforeHistoryRestore"
              @restored="(t) => emit('history-restored', t)"
              @open-suggestion="(id, sid, botId) => emit('history-open-suggestion', id, sid, botId)"
              @compare="(oid, data, label) => emit('history-compare', oid, data, label)"
              @close-compare="emit('history-close-compare')"
            />
          </template>
        </RightDock>
        <div
          v-else-if="reviewOpen && !focusMode && !sliceMode"
          class="review"
          :class="{ 'review--collapsed': collapsed }"
          data-test="review"
        >
          <ReviewPanel
            :items="suggestions"
            :list-items="reviewListItems"
            :suggestion-count="filteredSuggestions.length"
            :show-resolved="showResolved"
            :book-changes="reviewTarget ? changes : undefined"
            :chapter-groups="reviewTarget ? bookChapterGroups : undefined"
            :active-scroll-key="reviewTarget ? reviewActiveScrollKey : undefined"
            :follow="reviewTarget ? (reviewFollow ?? true) : true"
            :load-failed="!!loadError"
            :filter="filter"
            :change-ids="changeIds ?? null"
            :current-key="currentKey"
            :collapsed="collapsed"
            :busy="!editor?.isEditable"
            :labels="labelAuthor"
            @select="select"
            @prev="move(-1)"
            @next="move(1)"
            @decide-one="decideOne"
            @decide-visible="decideVisible"
            @toggle-collapsed="collapsed = !collapsed"
            @select-view="onSelectView"
            @clear-change-ids="emit('clear-change-ids')"
            @dismiss-one="dismissOne"
            @update:follow="emit('update:reviewFollow', $event)"
            @update:show-resolved="showResolved = $event"
            @comment-reply="(id, body) => emit('comment-reply', id, body)"
            @comment-resolve="(id, r) => emit('comment-resolve', id, r)"
          />
          <div class="visually-hidden" aria-live="polite" data-test="view-scope-live">
            {{ viewScopeLive }}
          </div>
        </div>
      </Teleport>
    </div>
    <div
      v-if="spellMenu || menuAt || overlapPopover || splitPopover"
      class="fixed inset-0 z-30 context-dismiss"
      data-test="context-dismiss"
      @mousedown.self.prevent="dismissContextOverlay"
      @click.self.prevent="dismissContextOverlay"
      @contextmenu.self.prevent="dismissContextOverlay"
    />
    <OverlapPopover
      v-if="overlapPopover"
      :x="overlapPopover.x"
      :y="overlapPopover.y"
      :entries="overlapEntries(overlapPopover.cluster)"
      :labels="labelAuthor"
      @decide="onOverlapDecide"
      @close="closeOverlapPopover"
    />
    <SpellMenu
      v-if="spellMenu"
      :x="spellMenu.x"
      :y="spellMenu.y"
      :issue="spellMenu.issue"
      @suggest="onSpellSuggest"
      @ignore="onSpellIgnore"
      @dictionary="onSpellDictionary"
      @close="spellMenu = null"
    />
    <SplitChapterPopover
      v-if="splitPopover"
      :x="splitPopover.x"
      :y="splitPopover.y"
      :title="splitPopover.title"
      :remove-line="splitPopover.removeLine"
      :return-focus="editor?.view.dom ?? null"
      @close="closeSplitPopover"
      @confirm="confirmSplit"
    />
    <ContextMenu
      v-if="menuAt"
      :x="menuAt.x"
      :y="menuAt.y"
      :disabled="menuDisabled"
      :active-style="menuActiveStyle"
      :show-chapter-group="!!chapterOpsEnabled && !sliceMode"
      :split-title="splitDisabledReason ?? undefined"
      :merge-prev-title="mergePrevDisabledReason"
      :copy-link-title="COPY_LINK_DISABLED_REASON"
      @select="onContextMenuSelect"
      @close="menuAt = null"
    />
    <ShortcutsSheet v-if="shortcutsOpen" @close="shortcutsOpen = false" />
    <template v-if="focusMode">
      <div class="sh-esc" data-test="focus-pill">
        Focus mode · press <kbd class="sh-kbd">Esc</kbd> to exit
        <button
          type="button"
          class="sh-tbtn sh-icon"
          data-test="focus-exit"
          aria-label="Exit focus mode"
          @click="focusMode = false"
        >
          ×
        </button>
      </div>
      <div class="sh-fwc" data-test="focus-words">
        {{ (chapterWords ?? 0).toLocaleString('en-US') }} words
      </div>
    </template>
    <Teleport
      :to="statusTarget || 'body'"
      :disabled="!statusTarget || sliceMode || focusMode"
      defer
    >
      <StatusBar
        v-if="!appFooterEditor && !focusMode && !sliceMode"
        v-model:zoom="zoom"
        :word-count="bookWords ?? chapterWords"
        :selection-words="selectionWords || undefined"
        :track-changes="tracking"
        :save="manuscriptSave"
        :story-notes-open="storyNotesOpen"
        :story-notes-panel-id="storyNotesPanelId"
        @toggle-story-notes="emit('toggle-story-notes')"
        @save-retry="emit('save-retry')"
      />
    </Teleport>
  </div>
</template>

<style>
.manuscript-editor .load-error,
.editor-error-region .load-error {
  border: 1px solid var(--ct-danger);
  border-radius: var(--ct-radius-md);
  background: var(--ct-danger-bg);
  color: var(--ct-danger);
  padding: var(--ct-space-2) var(--ct-space-3);
}
.manuscript-editor {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
}
.manuscript-editor--slice {
  height: auto;
}
.manuscript-editor--slice .page-sheet {
  margin-top: var(--ct-space-4);
  margin-bottom: var(--ct-space-4);
  box-shadow: none;
}
.manuscript-editor .body {
  flex: 1;
  min-height: 0;
  display: grid;
  grid-template-columns: 1fr auto;
}
.manuscript-editor .body.no-review {
  grid-template-columns: 1fr;
}
.manuscript-editor .body > .desk {
  min-height: 0;
}
/* 864 px page height at 100% zoom until real pagination lands (RAD-227). Side padding on the
   sheet sits outside the text measure (RAD-105).
   #92: on a narrow desk the page narrows with the desk (minus gutters and margin notes), never
   below 440px. The parent closes the outline before it would go lower. */
.manuscript-editor .page-sheet {
  width: max(var(--ct-page-min-w), 100% - 2 * var(--ct-page-gutter) - var(--ct-page-notes-room));
  background-image: repeating-linear-gradient(
    to bottom,
    transparent 0 863px,
    var(--ct-border) 863px 864px
  );
}
/* #96: the writer forced the outline open on a narrow desk. The page may shrink to 320px so it
   never overflows the desk; the 24px gutters stay, so text never touches the review panel. */
.manuscript-editor .desk--outline-forced .page-sheet {
  width: max(
    var(--ct-page-forced-min-w),
    100% - 2 * var(--ct-page-gutter) - var(--ct-page-notes-room)
  );
}
.manuscript-editor .page-sheet.page-sheet--narrow {
  padding-left: var(--ct-space-8);
  padding-right: var(--ct-space-8);
}
.manuscript-editor .page .tiptap {
  max-width: var(--ct-measure-page);
  margin-left: auto;
  margin-right: auto;
  font-family: var(--ct-font-manuscript);
  font-size: var(--ct-text-page);
  line-height: var(--ct-leading-body);
  color: var(--ct-text);
  outline: none;
}
.manuscript-editor .page .tiptap h1 {
  font-family: var(--ct-font-manuscript);
  font-weight: 400;
  text-align: center;
}
.manuscript-editor .chapter-label {
  max-width: var(--ct-measure-page);
  margin-left: auto;
  margin-right: auto;
  margin-bottom: var(--ct-space-2);
  font-family: var(--ct-font-manuscript);
  font-variant: small-caps;
  letter-spacing: 0.18em;
  text-align: center;
  text-transform: lowercase;
  color: var(--ct-text-muted);
}
.tiptap p {
  margin: 0;
  text-indent: 1.5em;
}
.tiptap p.p-first,
.tiptap p.p-centered,
.tiptap p.p-epigraph {
  text-indent: 0;
}
.tiptap p.p-block_quote {
  margin: 0.5em 2em;
  text-indent: 0;
}
.tiptap p.p-epigraph {
  margin: 0.5em 3em;
  font-style: italic;
}
.tiptap p.p-verse {
  text-indent: 0;
  padding-left: 2em;
  white-space: pre-wrap;
}
.tiptap p.p-centered {
  text-align: center;
}
.tiptap .scene-break {
  text-align: center;
  margin: var(--ct-space-4) 0;
  color: var(--ct-text);
  user-select: none;
}
.tiptap .page-break {
  border-top: 1px dashed var(--ct-border-strong);
  margin: 1em 0;
}
.smallcaps {
  font-variant: small-caps;
}
/* Filtered-out authors: display-only; marks stay in the doc (branch view). */
.tiptap ins.suggestion-insert:has(.suggestion-filter-hidden-insert) {
  display: none;
}
.tiptap ins.suggestion-insert:has(.suggestion-filter-hidden-insert),
.tiptap del.suggestion-delete:has(.suggestion-filter-hidden-delete) {
  text-decoration: none;
  background: none;
}
.tiptap .suggestion-filter-hidden {
  pointer-events: none;
  user-select: none;
  background: none;
  text-decoration: none;
}
.tiptap .suggestion-filter-hidden-insert {
  color: inherit;
}
.tiptap .suggestion-filter-hidden-delete {
  color: inherit;
}
/* Paint on the decoration node: --ct-suggest-* resolve from its --ct-suggester, not the page. */
.tiptap ins.suggestion-insert [data-suggester] {
  color: var(--ct-text);
  background: var(--ct-suggest-insert-bg);
  text-decoration: underline 2px var(--ct-suggest-insert-underline);
  text-underline-offset: 3px;
}
.tiptap del.suggestion-delete [data-suggester] {
  color: var(--ct-suggest-delete-text);
  background: var(--ct-suggest-delete-bg);
  text-decoration: line-through 2px var(--ct-suggest-delete-strike);
}
/* Filtered-out authors: beat per-author paint on nested decorations (#50). */
.tiptap ins.suggestion-insert:has(.suggestion-filter-hidden-insert) [data-suggester],
.tiptap del.suggestion-delete:has(.suggestion-filter-hidden-delete) [data-suggester] {
  background: none;
  text-decoration: none;
}
.tiptap ins.suggestion-insert:has(.suggestion-filter-hidden-insert) [data-suggester] {
  color: inherit;
}
.tiptap del.suggestion-delete:has(.suggestion-filter-hidden-delete) [data-suggester] {
  color: inherit;
}
.tiptap span.format-change [data-suggester] {
  background: var(--ct-suggest-format-bg);
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--ct-suggest-format-outline) 45%, transparent);
  border-radius: 2px;
}
.tiptap span.format-change:has(.suggestion-filter-hidden-format) [data-suggester] {
  background: none;
  box-shadow: none;
}
.tiptap .comment-anchor {
  background: var(--ct-comment-bg);
  color: inherit;
  border-radius: 2px;
  border-bottom: 2px solid transparent;
  cursor: pointer;
  transition:
    background 0.12s ease,
    box-shadow 0.12s ease,
    border-color 0.12s ease;
}
.tiptap .comment-anchor:hover:not(.comment-anchor--selected),
.tiptap .comment-anchor.comment-anchor--hover:not(.comment-anchor--selected) {
  background: color-mix(in srgb, var(--ct-comment-bg) 78%, var(--ct-warning) 22%);
}
.tiptap .comment-anchor.comment-anchor--selected {
  background: var(--ct-comment-bg);
  border-bottom-color: var(--ct-accent);
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--ct-accent) 35%, transparent);
}
.tiptap .find-match {
  background: var(--ct-selected-bg);
  border-radius: 2px;
}
.tiptap .find-match--active {
  outline: 2px solid var(--ct-accent);
  outline-offset: -2px;
}
.tiptap .spell-lint {
  text-decoration-line: underline;
  text-decoration-style: wavy;
  text-decoration-thickness: 2px;
  text-underline-offset: 3px;
}
.tiptap .spell-lint--spelling {
  text-decoration-color: var(--ct-spell);
}
.tiptap .spell-lint--grammar {
  text-decoration-color: var(--ct-grammar);
}
.manuscript-editor .desk:has(> .sh-margin) {
  --ct-page-notes-room: calc(var(--ct-margin-notes-w) + var(--ct-space-4));
}
/* #97: like the page, a note card never touches the review panel. */
.manuscript-editor .desk > .sh-margin {
  margin-right: var(--ct-space-4);
}
.manuscript-editor .review,
.manuscript-editor .right-dock-host {
  display: flex;
  flex-direction: column;
  min-height: 0;
  flex: 1;
  overflow-y: auto;
  background: var(--ct-surface);
}
.continuous-review-rail .review,
.continuous-review-rail .right-dock-host {
  display: flex;
  flex-direction: column;
  min-height: 0;
  flex: 1;
  overflow-y: auto;
  background: var(--ct-surface);
}
.manuscript-editor .review > :first-child,
.manuscript-editor .right-dock-host > :first-child {
  flex: none;
}
.continuous-review-rail .review > :first-child,
.continuous-review-rail .right-dock-host > :first-child {
  flex: none;
}
/* #90: the open review column has a fixed width (400px; 320px below 1200px), so its contents
   (e.g. the comments empty state) can't widen it over the page. The desk keeps the rest and
   scrolls the page, which never sits under a panel. The collapsed rail keeps its own width.
   #92: it never narrows below --ct-panel-w-narrow to make room for the page. */
.manuscript-editor .review:not(.review--collapsed),
.manuscript-editor .right-dock-host {
  box-sizing: border-box;
  width: var(--ct-panel-w);
  min-width: var(--ct-panel-w-narrow);
}
.continuous-review-rail .review:not(.review--collapsed),
.continuous-review-rail .right-dock-host {
  box-sizing: border-box;
  width: var(--ct-panel-w);
  min-width: var(--ct-panel-w-narrow);
  height: 100%;
}
.manuscript-editor .review:not(.review--collapsed) > *,
.manuscript-editor .right-dock-host > * {
  box-sizing: border-box;
  width: 100%;
  min-width: 0;
}
.continuous-review-rail .review:not(.review--collapsed) > *,
.continuous-review-rail .right-dock-host > * {
  box-sizing: border-box;
  width: 100%;
  min-width: 0;
}
@media (max-width: 1199.98px) {
  .manuscript-editor .review:not(.review--collapsed),
  .manuscript-editor .right-dock-host {
    width: var(--ct-panel-w-narrow);
  }
  .continuous-review-rail .review:not(.review--collapsed),
  .continuous-review-rail .right-dock-host {
    width: var(--ct-panel-w-narrow);
  }
}
.manuscript-editor .comments-empty,
.continuous-review-rail .comments-empty {
  margin-top: var(--ct-space-4);
}
.manuscript-editor .comments,
.continuous-review-rail .comments {
  width: 100%;
  max-width: 100%;
  box-sizing: border-box;
  padding: var(--ct-space-3);
  border-left: 1px solid var(--ct-border);
  border-top: 1px solid var(--ct-border);
  font-family: var(--ct-font-ui);
  font-size: var(--ct-text-sm);
  flex: none;
}
.review-comment-head {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: var(--ct-space-1);
}
.review-comment-author {
  color: var(--ct-text);
}
.review-comment-quote {
  display: block;
  margin: var(--ct-space-2) 0 0;
  quotes: none;
}
.manuscript-editor .comments ul,
.continuous-review-rail .comments ul {
  padding-left: var(--ct-space-4);
  list-style: none;
  margin: 0;
}
.manuscript-editor .comments li,
.continuous-review-rail .comments li {
  margin-bottom: var(--ct-space-2);
  padding: var(--ct-space-2) var(--ct-space-3);
  border-radius: var(--ct-radius-md);
  border: 1px solid var(--ct-border);
  cursor: pointer;
}
.manuscript-editor .comments li:not(.selected):hover,
.continuous-review-rail .comments li:not(.selected):hover {
  background: color-mix(in srgb, var(--ct-comment-bg) 42%, transparent);
}
.manuscript-editor .comments li.selected,
.continuous-review-rail .comments li.selected {
  background: color-mix(in srgb, var(--ct-comment-bg) 45%, var(--ct-selected-bg));
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--ct-accent) 35%, transparent);
}
.manuscript-editor .muted {
  color: var(--ct-text-muted);
}
.manuscript-editor .desk {
  position: relative;
}
.me-track-prompt {
  position: absolute;
  top: var(--ct-space-4);
  right: var(--ct-space-4);
  z-index: 25;
  max-width: min(440px, calc(100% - var(--ct-space-8)));
}
.me-track-prompt--wide {
  max-width: min(520px, calc(100% - var(--ct-space-8)));
  padding: var(--ct-space-4);
  border: 1px solid var(--ct-border);
  border-radius: var(--ct-radius-lg);
  background: var(--ct-surface-raised);
  box-shadow: var(--ct-elevation-3);
}
.manuscript-editor .visually-hidden {
  position: absolute;
  width: 1px;
  height: 1px;
  overflow: hidden;
  clip: rect(0 0 0 0);
  white-space: nowrap;
}
</style>
