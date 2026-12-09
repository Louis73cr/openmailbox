import type { ComposerAttachment } from './attachments';

/** Browser files as attachments: blob URLs, uploaded at send (modules/mail-core/src/index.web.ts). */
export const asAttachments = (files: File[]): ComposerAttachment[] =>
  files.map((file) => ({
    path: URL.createObjectURL(file),
    filename: file.name || `image.${file.type.split('/')[1] || 'png'}`,
    mimeType: file.type || 'application/octet-stream',
    size: file.size,
  }));

/** Dropped files, and every file inside dropped folders. Entries must be taken during the drop event. */
export function droppedFiles(data: DataTransfer): Promise<File[]> {
  const entries = Array.from(data.items, (item) => item.webkitGetAsEntry?.()).filter((entry): entry is FileSystemEntry => !!entry);
  if (entries.length === 0) return Promise.resolve(Array.from(data.files));
  return Promise.all(entries.map(walk)).then((lists) => lists.flat());
}

async function walk(entry: FileSystemEntry): Promise<File[]> {
  if (entry.isFile) return [await new Promise<File>((resolve, reject) => (entry as FileSystemFileEntry).file(resolve, reject))];
  const reader = (entry as FileSystemDirectoryEntry).createReader();
  const children: FileSystemEntry[] = [];
  // readEntries gives batches (100 in Chrome) until an empty one.
  for (;;) {
    const batch = await new Promise<FileSystemEntry[]>((resolve, reject) => reader.readEntries(resolve, reject));
    if (batch.length === 0) break;
    children.push(...batch);
  }
  return (await Promise.all(children.map(walk))).flat();
}
