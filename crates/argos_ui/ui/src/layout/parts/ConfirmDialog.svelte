<script lang="ts">
  /**
   * The question asked before a run loses something it cannot get back.
   *
   * Neither answer wears the action's accent: one of them gives up hours and
   * the other changes nothing, and an accent on either would be the window
   * recommending an answer it has no business recommending. The safe one has
   * the focus, so the key a dialog is dismissed with by reflex keeps the run.
   */
  import Button from './Button.svelte';
  import Dialog from './Dialog.svelte';

  let {
    title,
    text,
    confirm,
    keep,
    onConfirm,
    onKeep,
  }: {
    title: string;
    /** What is lost by going ahead, and what to do instead. */
    text: string;
    /** The label of the answer that goes ahead. */
    confirm: string;
    /** The label of the answer that changes nothing. */
    keep: string;
    onConfirm: () => void;
    /** Also what every way of dismissing the dialog means. */
    onKeep: () => void;
  } = $props();
</script>

<Dialog {title} width="32rem" onClose={onKeep}>
  <p>{text}</p>
  <div class="buttons">
    <Button onclick={onConfirm}>{confirm}</Button>
    <!-- svelte-ignore a11y_autofocus -->
    <Button autofocus onclick={onKeep}>{keep}</Button>
  </div>
</Dialog>

<style>
  p {
    margin: 0;
    max-width: var(--measure);
  }

  .buttons {
    display: flex;
    justify-content: flex-end;
    gap: var(--space-3);
    margin-top: var(--space-6);
  }
</style>
