import { useRouter } from 'expo-router';

import { AccountSetupFlow } from '@/features/accounts/components/AccountSetupFlow';
import { requestNotificationPermission } from '@/services/notifications';

export default function OnboardingScreen() {
  const router = useRouter();
  return (
    <AccountSetupFlow
      // Opened from the app (not the first launch): a way out, on web too where there is no back key.
      onClose={router.canGoBack() ? () => router.back() : undefined}
      onDone={() => {
        requestNotificationPermission()
          .catch(() => false)
          .finally(() => router.replace('/'));
      }}
    />
  );
}
