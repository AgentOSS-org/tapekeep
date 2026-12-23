export function outputBlocks(text: string): string[] {
  return text.match(/(?:[^\n]*\n){1,200}|[^\n]+/g) ?? [];
}

export function jsonPieces(text: string): string[] {
  return text.match(/[^]{1,50000}(?=[ -~]|$)|[^]{1,50000}/gu) ?? [];
}
