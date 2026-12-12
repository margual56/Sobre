<script lang="ts">
  let { label, hint = "", checked = $bindable(), onchange }: {
    label: string; hint?: string; checked: boolean; onchange: () => unknown;
  } = $props();
</script>

<label class="setting">
  <span>{label}{#if hint}<small>{hint}</small>{/if}</span>
  <input type="checkbox" role="switch" class="switch" bind:checked {onchange} />
</label>
