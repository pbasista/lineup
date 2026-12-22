import { t } from './i18n.js';

export const sponsorCategories = [
  ['sponsor', t('Sponsor')], ['intro', t('Intro / intermission')], ['outro', t('Outro / credits')],
  ['selfpromo', t('Self-promotion')], ['interaction', t('Interaction reminder')], ['filler', t('Filler')],
  ['preview', t('Preview / recap')], ['music_offtopic', t('Non-music section')], ['hook', t('Hook / teaser')],
];

export const defaultSponsorCategories = sponsorCategories.slice(0, 5).map(([id]) => id);
const labels = new Map(sponsorCategories);

export function sponsorLabel(category) {
  return labels.get(category) ?? category;
}
