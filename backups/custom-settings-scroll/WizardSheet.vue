<script setup>
// 统一面板（sheet）：所有确认框 / 详细调整 / 驱动进度共用同一形态。
// macOS sheet 版式：标题靠左 + 右上角 ×，主按钮右下角。
// size：s=确认框 · m=中等表单 · l=逐项详细调整
import { nextTick, onBeforeUnmount, ref, useId, watch } from 'vue'

const props = defineProps({
  open: { type: Boolean, default: false },
  title: { type: String, default: '' },
  size: { type: String, default: 's' },
  closable: { type: Boolean, default: true },     // 显示 ×
  scrimClose: { type: Boolean, default: true },   // 点遮罩空白 = 关闭
})
const emit = defineEmits(['close'])

const dialog = ref(null)
const titleId = useId()

watch(
  () => props.open,
  async (open) => {
    if (!open) {
      dialog.value?.close()
      return
    }
    await nextTick()
    if (props.open && dialog.value && !dialog.value.open) {
      dialog.value.showModal()
    }
  },
  { immediate: true }
)

onBeforeUnmount(() => dialog.value?.close())
</script>

<template>
  <dialog
    ref="dialog"
    class="sheet-scrim"
    :aria-labelledby="title ? titleId : undefined"
    :aria-label="title ? undefined : '对话框'"
    @cancel.prevent="closable && emit('close')"
    @click.self="scrimClose && emit('close')"
    @keydown.alt.left.stop.prevent
    @keydown.alt.right.stop.prevent
  >
    <div v-if="open" class="sheet" :class="`sheet--${size}`">
      <div class="sheet-head">
        <span :id="titleId" class="sheet-title">{{ title }}</span>
        <button v-if="closable" type="button" class="sheet-close" aria-label="关闭" @click="emit('close')">
          <svg width="12" height="12" viewBox="0 0 14 14" fill="none" aria-hidden="true">
            <path d="M2 2L12 12M12 2L2 12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" />
          </svg>
        </button>
      </div>
      <div class="sheet-body" tabindex="0" role="region" aria-label="面板内容">
        <slot />
      </div>
      <div v-if="$slots.footer" class="sheet-foot">
        <slot name="footer" />
      </div>
    </div>
  </dialog>
</template>
