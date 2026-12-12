<script lang="ts">
  import { app } from "$lib/app.svelte";

  function keys(e: KeyboardEvent) {
    if (e.key !== "Escape") return;
    e.stopPropagation();
    app.question?.answer(false);
  }
</script>

{#if app.question}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="overlay top" onkeydown={keys}>
    <div class="modal ask">
      <p class="selectable">{app.question.text}</p>
      <div class="row end">
        <button class="btn" onclick={() => app.question?.answer(false)}>Cancel</button>
        <!-- svelte-ignore a11y_autofocus -->
        <button class="btn primary" autofocus onclick={() => app.question?.answer(true)}>{app.question.ok}</button>
      </div>
    </div>
  </div>
{/if}

<style>
  .top { z-index: 40; }
  .ask { width: min(420px, calc(100vw - 32px)); }
  .ask p { margin: 0 0 18px; line-height: 1.5; white-space: pre-line; }
  .end { justify-content: flex-end; }
</style>
