import type { ExpoConfig } from 'expo/config';

import { version } from './package.json';

const [major, minor, patch] = version.split('.').map(Number);
const versionCode = major * 10000 + minor * 100 + patch;

// Passkey unlock (WebAuthn PRF) in the apps: a fixed domain serving apple-app-site-association and
// assetlinks.json for this app (INTEGRATIONS.md, "Passkeys"). Unset: no passkey option in the apps.
const passkeyRpId = process.env.PASSKEY_RP_ID || undefined;

const config: ExpoConfig = {
  name: 'Open Mailbox',
  slug: 'openmailbox',
  scheme: 'openmailbox',
  version,
  orientation: 'default',
  userInterfaceStyle: 'automatic',
  platforms: ['ios', 'android', 'web'],
  web: { output: 'single', bundler: 'metro', favicon: './assets/icon.png' },
  icon: './assets/icon.png',
  assetBundlePatterns: ['**/*'],

  ios: {
    supportsTablet: true,
    bundleIdentifier: 'com.soluce.openmailbox',
    ...(passkeyRpId ? { associatedDomains: [`webcredentials:${passkeyRpId}`] } : {}),
    icon: './assets/icon-ios.icon',
    infoPlist: {
      CFBundleDisplayName: 'Open Mailbox',
      ITSAppUsesNonExemptEncryption: false,
    },
  },

  android: {
    package: 'com.soluce.openmailbox',
    versionCode,
    // Legacy launchers (no adaptive icon mask): already rounded.
    icon: './assets/icon-rounded.png',
    adaptiveIcon: {
      foregroundImage: './assets/adaptive-icon.png',
      monochromeImage: './assets/adaptive-icon.png',
      backgroundColor: '#109be6',
    },
    softwareKeyboardLayoutMode: 'resize',
    allowBackup: false,
    blockedPermissions: ['android.permission.WRITE_CONTACTS'],
  },
  owner: "soluce",
  extra: {
    eas: {
      projectId: '8c646dba-55b4-4bf3-ac99-bedbc5d51dbd',
    },
    passkeyRpId,
  },
  plugins: [
    'expo-router',
    'expo-secure-store',
    'expo-localization',
    'expo-font',
    'expo-background-task',
    ['expo-notifications', { color: '#109be6' }],
    [
      'expo-contacts',
      {
        contactsPermission: 'Open Mailbox suggests addresses from your contacts while you write. They stay on this device.',
      },
    ],
    'expo-web-browser',
    [
      'expo-camera',
      {
        cameraPermission: 'Open Mailbox scans the QR code of a device you add to your sync chain. Nothing is recorded.',
        microphonePermission: false,
        recordAudioAndroid: false,
      },
    ],
    [
      'expo-image-picker',
      {
        photosPermission: 'Open Mailbox attaches the photos and videos you choose to your messages.',
        cameraPermission: false,
        microphonePermission: false,
      },
    ],
    [
      'expo-sharing',
      {
        ios: {
          enabled: true,
          activationRule: {
            supportsText: true,
            supportsWebUrlWithMaxCount: 1,
            supportsImageWithMaxCount: 10,
            supportsMovieWithMaxCount: 10,
            supportsFileWithMaxCount: 10,
          },
        },
        android: {
          enabled: true,
          singleShareMimeTypes: ['*/*'],
          multipleShareMimeTypes: ['*/*'],
        },
      },
    ],
    [
      'expo-splash-screen',
      {
        backgroundColor: '#ffffff',
        dark: { backgroundColor: '#000000' },
        android: {
          image: './assets/splash-icon.png',
          imageWidth: 200,
          resizeMode: 'contain',
          backgroundColor: '#109be6',
          dark: { image: './assets/splash-icon.png', backgroundColor: '#109be6' },
        },
      },
    ],
  ],

  experiments: {
    typedRoutes: false,
    // Web export served under a prefix: mail-web builds with `/__omw_base__` and swaps it for the
    // real prefix (Home Assistant ingress, sub-path) when serving the page and the bundles.
    ...(process.env.OMW_WEB_BASE ? { baseUrl: process.env.OMW_WEB_BASE } : {}),
  },
};

export default config;
