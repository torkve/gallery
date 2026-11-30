// Strings of the shared 8c pieces (pickers, bulk actions, export). The events and
// tags strings are loaded too: pickers and bulk actions use their keys.
import { addStrings } from '../../core/i18n.js';
import '../events/strings.js';
import '../tags/strings.js';

addStrings({
  en: {
    'export.bulk': 'Export…',
    'export.title': { one: 'Export {count} item', other: 'Export {count} items' },
    'export.variant': 'Files',
    'export.variant.original': 'Originals, unchanged',
    'export.variant.current': 'JPEG with edits applied',
    'export.maxDimension': 'Size',
    'export.fullSize': 'Full size',
    'export.px': 'At most {n} px',
    'export.quality': 'JPEG quality (1–100)',
    'export.includeMetadata': 'Write title, comment, tags and rating into the files',
    'export.start': 'Export as zip',
    'export.preparing': 'Preparing the archive…',
    'export.started': 'The download has started; your browser saves the archive.',
  },
  ru: {
    'export.bulk': 'Экспорт…',
    'export.title': { one: 'Экспорт {count} объекта', few: 'Экспорт {count} объектов', many: 'Экспорт {count} объектов', other: 'Экспорт {count} объекта' },
    'export.variant': 'Файлы',
    'export.variant.original': 'Оригиналы без изменений',
    'export.variant.current': 'JPEG с применёнными правками',
    'export.maxDimension': 'Размер',
    'export.fullSize': 'Полный размер',
    'export.px': 'Не больше {n} пикс.',
    'export.quality': 'Качество JPEG (1–100)',
    'export.includeMetadata': 'Записать в файлы название, комментарий, теги и оценку',
    'export.start': 'Экспорт в zip',
    'export.preparing': 'Подготовка архива…',
    'export.started': 'Загрузка началась; браузер сохранит архив.',
  },
});
