export function dialogBusyProps(busy: boolean) {
  return {
    showClose: !busy,
    closeOnClickModal: !busy,
    closeOnPressEscape: !busy,
  }
}
