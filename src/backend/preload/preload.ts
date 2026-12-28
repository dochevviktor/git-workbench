import { contextBridge, ipcRenderer } from 'electron';
import { createDesktopApi } from '../../frontend/react/bridge/create-desktop-api';

contextBridge.exposeInMainWorld(
  'desktop',
  createDesktopApi({
    invoke: (channel, payload) => ipcRenderer.invoke(channel, payload),
    on: (channel, listener) => {
      ipcRenderer.on(channel, listener);
    },
    removeListener: (channel, listener) => {
      ipcRenderer.removeListener(channel, listener);
    },
  }),
);
