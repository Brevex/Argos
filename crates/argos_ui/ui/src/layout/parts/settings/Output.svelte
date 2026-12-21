<script lang="ts">
  /** What reaches the destination folder, and how hard the machine works. */
  import { settings } from '../../../lib/settings.svelte';
  import Limit from './Limit.svelte';
  import Option from './Option.svelte';

  let { locked }: { locked: boolean } = $props();
</script>

<Option
  name="Thumbnails"
  about="Saves a small version of each recovered picture in a previews folder."
  checked={settings.previews}
  disabled={locked}
  onChange={(on) => settings.setFlag('previews', on)}
/>
<li>
  <Limit
    before="Save pictures of at least"
    after="pixels on the long side"
    about="Smaller ones, mostly icons and cache entries, are recorded in the manifest and not saved. Set 0 to save everything."
    value={settings.minLongSide}
    placeholder="300"
    disabled={locked}
    onChange={(value) => settings.setNumber('minLongSide', value)}
  />
</li>
<li>
  <Limit
    before="Use"
    after="worker threads"
    about="Left empty, the scan uses all the machine has. Fewer leaves room for other work."
    value={settings.jobs}
    placeholder="auto"
    min={1}
    disabled={locked}
    onChange={(value) => settings.setNumber('jobs', value)}
  />
</li>
