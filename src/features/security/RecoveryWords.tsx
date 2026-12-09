import { useState } from 'react';
import { StyleSheet, View } from 'react-native';
import { useTranslation } from 'react-i18next';
import { usePreventScreenCapture } from 'expo-screen-capture';
import * as Clipboard from 'expo-clipboard';

import { Button, Checkbox, FormSection, Typography } from '@/ui/components';

/** 24 words, shown once. No screenshots while they are on screen. */
export function RecoveryWords({ words, title, hint, onDone }: { words: string; title: string; hint: string; onDone: () => void }) {
  const { t } = useTranslation();
  usePreventScreenCapture('recovery-words');
  const [written, setWritten] = useState(false);
  const [copied, setCopied] = useState(false);
  return (
    <FormSection title={title} footer={hint}>
      <View style={styles.padded}>
        <View style={styles.words}>
          {words.split(' ').map((word, index) => (
            <Typography key={index} style={styles.word}>
              {word}
            </Typography>
          ))}
        </View>
        <Button
          title={copied ? t('sync.wordsCopied') : t('sync.copyWords')}
          variant="link"
          onPress={() =>
            // ponytail: not marked sensitive (expo-clipboard 57 has no option); add it when the SDK does.
            void Clipboard.setStringAsync(words).then(() => setCopied(true))
          }
        />
        <View style={styles.row}>
          <Checkbox checked={written} onPress={() => setWritten(!written)} accessibilityLabel={t('sync.wordsWritten')} />
          <Typography style={styles.flex} onPress={() => setWritten(!written)}>
            {t('sync.wordsWritten')}
          </Typography>
        </View>
        <Button title={t('sync.done')} disabled={!written} onPress={onDone} />
      </View>
    </FormSection>
  );
}

const styles = StyleSheet.create({
  flex: { flex: 1 },
  padded: { padding: 16, gap: 12 },
  row: { flexDirection: 'row', alignItems: 'center', gap: 12 },
  words: { flexDirection: 'row', flexWrap: 'wrap', rowGap: 6 },
  word: { width: '50%', fontVariant: ['tabular-nums'] },
});
