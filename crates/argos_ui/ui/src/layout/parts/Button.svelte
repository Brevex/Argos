<script lang="ts">
  /**
   * The button. Three kinds, and this interface uses no others: the one that
   * runs the job, the ordinary one, and the one that is a word in a sentence
   * rather than an object beside it.
   */
  import type { Snippet } from 'svelte';
  import type { HTMLButtonAttributes } from 'svelte/elements';

  let {
    kind = 'ordinary',
    large = false,
    width,
    children,
    ...rest
  }: HTMLButtonAttributes & {
    kind?: 'action' | 'ordinary' | 'link';
    /** The measures of the row under the figures, rather than of a form. */
    large?: boolean;
    /** Fixed, where a label that changes must not move what is beside it. */
    width?: string;
    children: Snippet;
  } = $props();
</script>

<button type="button" class={kind} class:large style:width {...rest}>
  {@render children()}
</button>

<style>
  button {
    flex: none;
    min-width: 5.4rem;
    padding: var(--space-2) var(--space-4);
    color: var(--button-text);
    background: var(--button);
    border: 1px solid var(--button-border);
    border-radius: var(--button-radius);
    box-shadow: var(--button-shadow);
    white-space: nowrap;
    cursor: default;
  }

  .large {
    padding: var(--control-pad) var(--space-5);
    font-size: var(--type-md);
  }

  button:hover:not(:disabled) {
    color: var(--button-text-hover);
    background: var(--button-hover);
    border-color: var(--button-border-hover);
  }

  button:active:not(:disabled) {
    background: var(--button-active);
    box-shadow: var(--button-shadow-active);
  }

  .action {
    color: var(--action-text);
    background: var(--action);
    border-color: var(--action-border);
    box-shadow: var(--action-shadow);
    animation: pulse var(--action-pulse-duration) ease infinite alternate;
  }

  .action:hover:not(:disabled) {
    color: var(--action-text-hover);
    background: var(--action-hover);
    border-color: var(--action-border);
  }

  .action:active:not(:disabled) {
    background: var(--action-active);
    box-shadow: var(--action-shadow-active);
    animation: none;
  }

  /* A button that cannot be pressed gives up its fill, accent included: a
     dimmed accent still looks like the thing to press. */
  button:disabled {
    color: var(--disabled-text);
    background: var(--button-disabled);
    border-color: var(--button-border-disabled);
    box-shadow: none;
    animation: none;
  }

  .link,
  .link:hover:not(:disabled),
  .link:active:not(:disabled),
  .link:disabled {
    min-width: 0;
    padding: 0;
    background: none;
    border: 0;
    box-shadow: none;
  }

  .link {
    color: var(--link);
    text-decoration: underline;
    text-underline-offset: 0.15em;
    cursor: pointer;
  }

  .link:hover:not(:disabled) {
    color: var(--link-hover);
  }

  .link:disabled {
    text-decoration: none;
    cursor: default;
  }

  /* The slow breathing of the button the Enter key would press, on the one
     desktop that had it. Every other theme gives it no duration, and then it
     never runs. */
  @keyframes pulse {
    to {
      box-shadow: var(--action-pulse);
    }
  }
</style>
