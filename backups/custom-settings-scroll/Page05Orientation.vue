<script setup>
import { state, notifyConfig } from '../composables/useGuide.js'

const orientations = [
  { value: 'horizontal', title: '横版', description: '悬浮窗横向排列，适合宽屏' },
  { value: 'vertical', title: '竖版', description: '悬浮窗纵向排列，适合侧边' },
]

const choose = v => {
  // 续篇 260：重复点同值不再重复写盘（一次点击 = 4 个 cfg 写入）
  if (state.orientation === v) return
  state.orientation = v
  notifyConfig({ orientation: v }) // 主程序悬浮窗实时切换横竖
}
</script>

<template>
  <section class="page">
    <div class="page-head r1">
      <h1 id="layout-orientation-title" class="t-title">选择布局方向</h1>
    </div>

    <div class="page-body">
      <fieldset class="orient-list r2" aria-labelledby="layout-orientation-title">
        <label
          v-for="option in orientations"
          :key="option.value"
          class="orient-card"
          :class="{ selected: state.orientation === option.value }"
        >
          <span class="mini-preview" :class="{ 'mini-preview--v': option.value === 'vertical' }" aria-hidden="true">
            <span class="mini-preview__bar"></span>
            <span class="mini-preview__bar"></span>
            <span class="mini-preview__bar"></span>
          </span>
          <span>
            <span class="orient-card__title">{{ option.title }}</span>
            <span class="orient-card__desc">{{ option.description }}</span>
          </span>
          <input
            class="orient-card__radio"
            type="radio"
            name="layout-orientation"
            :value="option.value"
            :checked="state.orientation === option.value"
            @change="choose(option.value)"
          />
        </label>
      </fieldset>
    </div>
  </section>
</template>
