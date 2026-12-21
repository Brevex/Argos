<script lang="ts" module>
  /**
   * The two things this tool does to a drive: read it for pictures, or copy it
   * so it never has to be read again.
   */
  export type Job = 'scan' | 'acquire';
</script>

<script lang="ts">
  /**
   * Which of the two jobs the button runs.
   *
   * A choice rather than two screens: the drive and the destination are the
   * same two questions either way, and only the words on them change. Equal
   * weight, because neither job is the advanced one.
   */
  import Radio from './Radio.svelte';

  let {
    job,
    disabled,
    onChange,
  }: { job: Job; disabled: boolean; onChange: (job: Job) => void } = $props();

  const JOBS: readonly { id: Job; name: string; about: string }[] = [
    {
      id: 'scan',
      name: 'Recover pictures',
      about: 'Saves deleted pictures to another drive.',
    },
    {
      id: 'acquire',
      name: 'Copy the drive to a file',
      about: 'Reads a failing drive once, to scan later.',
    },
  ];
</script>

<div class="jobs" role="radiogroup" aria-label="What to do with this drive">
  {#each JOBS as { id, name, about } (id)}
    <label class:selected={job === id} class:disabled>
      <Radio name="job" value={id} checked={job === id} {disabled} onSelect={() => onChange(id)} />
      <span class="words">
        <span class="name">{name}</span>
        <span class="about">{about}</span>
      </span>
    </label>
  {/each}
</div>

<style>
  .jobs {
    display: flex;
    gap: var(--space-3);
  }

  label {
    display: flex;
    flex: 1 1 0;
    gap: var(--space-4);
    min-width: 0;
    padding: var(--control-pad) var(--space-5);
    color: var(--text);
    background: var(--inset);
    border: 1px solid var(--inset-border);
    border-radius: var(--input-radius);
    box-shadow: var(--inset-shadow);
  }

  label:hover:not(.disabled, .selected) {
    background: var(--row-hover);
    border-color: var(--inset-border-hover);
  }

  /* An edge and a mark, and not the fill of a chosen row: the drive is the
     choice that matters most here, and two fills would be two answers to
     where to look. The edge is the one a field has while it is in use. */
  label.selected {
    border-color: var(--field-border-focus);
  }

  label:has(:focus-visible) {
    outline: var(--focus-outline);
    outline-offset: -3px;
  }

  .words {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    min-width: 0;
  }

  /* On the first line of the words rather than between the two. */
  label > :global(input) {
    margin-top: 0.18rem;
  }

  .about {
    font-size: var(--type-xs);
    color: var(--text-dim);
  }

  .disabled:not(.selected) :is(.name, .about) {
    color: var(--disabled-text);
  }
</style>
