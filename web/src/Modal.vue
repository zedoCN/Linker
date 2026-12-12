<script setup lang="ts">
import { DialogRoot, DialogPortal, DialogOverlay, DialogContent, DialogTitle, DialogDescription, DialogClose } from 'reka-ui'
import { X } from '@lucide/vue'
import { useSession } from './session'

defineProps<{ title: string; description: string }>()
defineEmits<{ close: [] }>()
const session = useSession()
</script>

<template>
  <DialogRoot open @update:open="open => { if (!open && !session.busy) $emit('close') }">
    <DialogPortal>
      <DialogOverlay class="shade"/>
      <DialogContent class="dialog box" @close-auto-focus="event => event.preventDefault()">
        <div class="split">
          <DialogTitle>{{ title }}</DialogTitle>
          <DialogClose class="icon" aria-label="关闭" :disabled="session.busy"><X/></DialogClose>
        </div>
        <DialogDescription class="muted explanation">{{ description }}</DialogDescription>
        <slot/>
      </DialogContent>
    </DialogPortal>
  </DialogRoot>
</template>

<style scoped>
.explanation { margin:8px 0 20px }
.shade { position:fixed; inset:0; background:#060709b8; z-index:10 }
.dialog { position:fixed; top:50%; left:50%; transform:translate(-50%,-50%); width:min(660px,94vw); max-height:90dvh; overflow:auto; padding:24px; z-index:11; box-shadow:0 20px 110px #0009; animation:enter .14s ease-out }
.dialog:has(#confirm) { width:min(420px,94vw) }
@keyframes enter { from { opacity:0; transform:translate(-50%,-48%) } }
@media(max-width:530px){.dialog {padding:16px}}
</style>
