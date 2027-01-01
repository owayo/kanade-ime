# Third-party notices

Kanade's original source is MIT licensed. Components retain their own licenses; MIT does not relicense bundled code or data.

| Component | Pin | License and notice |
|---|---|---|
| Conversion dictionary | System dictionary data 00–09 and the connection matrix of Mozc 3.35.6354, combined with Kanade’s MIT-licensed [additional vocabulary](../data/kanade-words.tsv) in `data/kanade.knd.gz`. `data/kanade.knd.sha256` pins its contents. `data/single_kanji.tsv` holds the single-kanji readings of the same release | BSD 3-Clause, and the licenses of IPAdic and the other sources named in the dictionary notice; `data/LICENSE.mozc` and `data/NOTICE.dictionary.txt`. Kanade includes none of Mozc's code |
| hasami | [v26.12.102](https://github.com/owayo/hasami/releases/tag/v26.12.102), shared with noslop in Cargo.lock | MIT code; embedded exception data also uses NAIST-2003, Apache-2.0 and BSD-3-Clause. Include its LICENSE, THIRD_PARTY_LICENSES.md, Apache license and builtin_exceptions.NOTICE; IME APIs are included upstream |
| Project analyzer | astro-sight `429f894188842b0ba183db766793d4aafca19e12` | MIT source and separately licensed dependencies. The macOS bundle includes `ANALYZER_LICENSES.md` with the pinned root, vendored packages and dependency notices; `project-analyzer.json` records its revision, version and signed-binary digest |
| noslop | [v26.12.102](https://github.com/owayo/noslop/releases/tag/v26.12.102) | MIT; its repository LICENSE |
| GPUI preview crates | =0.3.16 | Apache-2.0; crate license files |
| Settings text entry | GPUI =0.3.12 input example, adapted locally | Apache-2.0; `crates/kanade-ui/LICENSE-APACHE`. The native text field retains the upstream notice and adds bounded drafts, horizontal scrolling and dictionary-field presentation. The UI crate combines MIT and Apache-2.0 source; the collected GPUI notice includes the full Apache license |
| llama.cpp / Rust FFI | `locks/llm.lock.toml` and Cargo.lock | llama.cpp: MIT; llama-cpp-sys-2: MIT OR Apache-2.0. The optional worker's bundled runtime and available vendor notices are collected into CARGO_LICENSES.md |
| Rust dependencies | Cargo.lock | Individual crate license files |
| Kana to English spellings | SudachiDict raw v1, 20261015 | Copyright (c) 2017–2023 Works Applications Co., Ltd. Kanade extracts readings and Latin spellings, ranks homophones and adds calendar variants. Both installers include `SudachiDict-LEGAL.txt` and the Apache License 2.0 in `LICENSE-APACHE-2.0.hasami`. [Upstream notices](https://github.com/WorksApplications/SudachiDict/blob/v20261015/LEGAL) |
| Emoji readings | `locks/emoji.lock.json` and generated manifest | emojibase-data, emoji-ja and emojilib: MIT; Unicode emoji sequences and CLDR data: Unicode License V3. Exact source notices and the pinned IPAdic reading-data notice are in `crates/kanade-emoji/data/notices` and copied into the app bundle |

The build copies the conversion dictionary's license and notice, hasami's code/data notices and collected Cargo dependency licenses into the macOS bundle and the Windows installer. hasami's sentence exception table is embedded even without a separate dictionary file, so its data notices always accompany the binary. Before distribution, audit the collected notices for the exact release. A developer bundle is not a distribution package.

The optional IPAdic `.hsd` dictionary is acquired separately from hasami release v26.11.103. Its artifact pin in `locks/dictionary.lock.toml` is independent of the library commit; both use dictionary format v6. Preserve its IPAdic copyright and license notices with the dictionary.

The Windows and macOS installers include Tsumugi for local use under LicenseRef-Kanade-Model-1.0. The import dialog displays the file identity, model license identifier and local-processing terms. [Tsumugi model](llm.md#tsumugi-model) · [Training data](#tsumugi-training-data)

To regenerate the spelling index, save both pinned archives in the same directory and run `python tools/english_spellings.py <archive-directory>` with Python 3.11 or later. The generator checks both archive digests before writing the index. [Small lexicon](https://sudachi.s3.ap-northeast-1.amazonaws.com/sudachidict-raw/v1/20261015/small_lex.zip) · [Core lexicon](https://sudachi.s3.ap-northeast-1.amazonaws.com/sudachidict-raw/v1/20261015/core_lex.zip)

## Windows installer

The Windows EXE includes WiX Burn from WiX 4.0.6, licensed under the Microsoft Reciprocal License (MS-RL). Its Japanese bootstrapper localization is adapted from the same version under that license. [WIX-LICENSE.txt](../packaging/windows/WIX-LICENSE.txt) contains the notice and terms and is installed with the Windows payload. WiX source: https://github.com/wixtoolset/wix4/tree/v4.0.6.

## Tsumugi training data

The installers contain the Tsumugi weights and none of the text the weights were trained on. The training text came from these sources. Readings were added to it, and passages were cut into conversion examples.

Tsumugi 26.12.101 builds on 26.12.100. Additional synthetic examples of Japanese homophones were used to adjust selected character embeddings. The vocabulary and character probability table are unchanged.

Tsumugi 26.12.100 is the average of two sets of weights: those of 26.11.107, and weights trained again from an earlier state of 26.11.107 on the same examples, with a larger share of the examples from Aozora Bunko, the statutes and the generated sentences. It has the sources of 26.11.107 and no other.

| Source | Credit and terms |
|---|---|
| Japanese Wikipedia | Text by the contributors of Japanese Wikipedia, licensed under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Tsumugi 26.11.105, 26.11.107 and 26.12.100 took their examples from 1,260,029 articles of the `20231101.ja` snapshot in the [wikimedia/wikipedia dataset](https://huggingface.co/datasets/wikimedia/wikipedia). The articles and sentences used for measurement were left out. An article and its authors are found at `https://ja.wikipedia.org/?curid=<page ID>` |
| Tatoeba | Japanese sentences contributed by the users of [Tatoeba](https://tatoeba.org/). Tatoeba provides its sentence exports under [CC BY 2.0 FR](https://creativecommons.org/licenses/by/2.0/fr/). Tsumugi 26.11.107 and 26.12.100 took examples from 236,224 sentences of the export `jpn_sentences_detailed.tsv.bz2` of 28 November 2026. The sentences held out for measurement were left out. The export names a contributor for 141,101 of these sentences and none for the other 95,123. The 1,422 names are [listed below](#tatoeba-contributors). A sentence and its contributor are found at `https://tatoeba.org/sentences/show/<sentence ID>` |
| RealPersonaChat | Utterances of the chat corpus published by the [RealPersonaChat project](https://github.com/nu-dialogue/real-persona-chat/tree/28d0b6b3865b29cabc26c230a2db37cdf315e937) under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Its README names the papers to cite, Yamashita et al. (PACLIC 37, 2023) among them. Tsumugi 26.11.107 and 26.12.100 took examples from 360,882 utterances of 12,031 dialogues at that commit. The dialogues held out for measurement were left out. Only the text of the utterances was used. The markers that stand for speaker names were replaced with common names, and utterances with masked personal information were left out. The README asks users not to try to identify individuals from the data and not to use it to impersonate a speaker |
| Aozora Bunko | Works whose term of copyright has ended, entered and proofread by the volunteers of [Aozora Bunko](https://www.aozora.gr.jp/) |
| e-Gov 法令検索 | Statutes published by [e-Gov 法令検索](https://laws.e-gov.go.jp/) |
| Generated sentences | Sentences written for training with language models. For Tsumugi 26.11.107 and 26.12.100, 100,000 more were assembled from tables of names, honorifics and everyday loanwords and from sentence patterns, all written for this purpose in the same way |

hasami and its dictionaries supplied the readings, and the Mozc dictionary supplied the candidate spellings that the weights learned to compare. Both are listed above with their notices.

### Tatoeba contributors

The export names these 1,422 contributors for the Tatoeba sentences that Tsumugi 26.11.107 and 26.12.100 took examples from. The names are written as the export gives them.

```text
007tokyo, 00shoujikisou, 58mph, 6b, 6jou, 7evenbananas, 888goober888, 902308, 999yudai, __, _minwoo,
_s1v3_, A2, aapang94, aapiane09, AaronCaseyIs, abbymae111, abcd, Abcormal, abiniz, abyssalalice, AC,
acbarbosa, AdamRotmil, adaycito, adjlyhwwn, adlnbvrtn, admiral, Adou_Fr, Adrien_FR, adrien_mxm,
aer4321, Ag12x, agapionok, agatusss, agrant, agro1986, ahlisbon, Ahmet, AidanVidal, ainurshakirov,
Aj, Aji, ajje, aka, aka_aj, akaihen, akakunai, Akatsuki, AkeruT, Ako, al_ex_an_der, AlanRominger,
Alba, Album9505, Aldain, alec, Aleco, Alexander_M, AlexJ22, AlexM, alexvinidiktov, aliast, alicetia,
aliene, Alifono, alissa, alkhteng, alleins18, alphafour, alreadytired, Alska, alvations,
alvinsbored, Amamelia, Amasugi, AmberShadow, amcp, Amgaray, Amuro, amuzak1119, anaga27, anankei,
andresangelini, Andy_Andy, angemon, Angie_89, ANH_DAO, anhgosho, Anidejee, anjin, anko, Ann74,
Anna00, Anna10, Anri, Anthaus, antmya, antyriad, aoi0913, AoTsuki, Apex, Apulia03, Aquatack,
aquatius, arahlen, archer_root, ari_diary, Ariel131, arihato, Arkylie, arnab, Arraroak, aruhuredo,
asakoasakoasako03, Asakurayoh11, Asari, asosan, Asynja, atitarev, atmarksharp, atomsk,
Attack_Infantry, aungkyisoe41, Aurix, autuno, auxitt, avidrucker, avirex, Aya, ayc, b1013226_K,
babayoshihiko, baetota, Bah_Dure, bajama, bajolo, Balamax, Barbiche0, Batko, batou187, battalgazi,
bbegrizzly, bbranigin, beachcomb, beauzavier, betaner, bgertzfield, bhwitz, bigdisc0very,
billt_estates, birdie, Bl00dAdAnA, Blanka_Meduzo, blay_paul, bluedragon123, BlueLagoon, bluepie88,
bluesapphjre, bluwy, bmorsello, Bobob, bobson, bojana, bolaurent, BooMie, boracasli2, boscowitch,
bourdu, boxeur, bretsky, Brin, Brunosprak, brymck, buidinhba5, bunbuku, Buri, busic,
Butterbur_Umbrella, Byna, Cabo, cafe, cafeclimate, caiocloud, Cak_ypa2010, cameosis, cameron,
camilo1903, Capellini, captain_udon, CarlB, carols, cartals, CaspieChi, caste1998, catakaoe,
Catamenia321, Catedral, cavichonti, cc_neko, cedo, cenk, chaarii_jpn, chaDQI, chanchan, charleskwc,
chawaywang, chdarwin, cheakira, cheeheerow, chellykins, chiedegozaru, chihiro, Chimera, CHNO,
Chrikaru, Christophe, Chuck, Chus, cia_UnitedStatesNa13, Cif, ckmr, claudiofreitas, Clediomar,
Cliff_Tatoeba, Clive, cntrational, Coella, coffeeclimate, cogas, cojcoj, ColawithIce, conseque,
contour, cost_, Covered, cremino, croquettegucci, cumori, CuteGirlLeia, cwil, D0UG, dadidas,
daichan, daifons, Daisaku_KUBO, dajkalaszlo, dalacin, dan, DanaDescalza, Danamzdame, Danberry,
DancingHorses, dancurtis, danieljtah, danielshi, danieru2462, Danquebec, darckense, darkgaze,
DarkHollow, darklulu, dastermaf, DavidNguyen, Dayvison, dbahasa, Deagger, demilune, demiurgastel,
DemonicSatori, Denizar, deparuma, deredere, dericteng, DeSha, dexireo, deyan97, deysub, dfordivam,
dickman, DiePain, DiffEquation, diviner, DJ_Saidez, dnjst, doemaar14, dominix4444, Don, Doremi391,
Dorenda, dotheduyet1999, DozoDomo, dpakshimpo, drakeling, dreamer, dryhay, duke, Duophased,
Dusun_Les, dusya, Duwareon, dvalmont, e4zh1nmcz, eadbannon, Earthlark, eastasiastudent, Ebichan,
ebonheart, Eclipse5632, EdwinPujols, Edy_Wolf, einasmuhamad, eirik174, El_mas_capo, eladi96,
elefseria, elencw, elenderg, ellasevia, elmassoudi, Elsanto, eltohaga, emika, emilyclare,
emmettricks, emptybook, enclectm, end, Endrio, enebi, Enigma_Window, ensana, enzubii, ErnestoIslas,
eS, Espi, etecachegois, etok, europeanlanguages, Eva420, everylanguage, evkon, ewanf, ExampleDoer,
excaelestis, ezura50, fabioedri, factor828, fadhil_riyanto, fafs, Fainda, faleman, Fara,
faraway9911, Farkas, fatih, fcbond, fdelbrayelle, FEN1X64, fenfang557, fengrim, Fenrir, ferbigode,
fercheung, feudalism, fgreco, Fingerhut, FiRez, fischer543, fishda, fjay69, Flarona, flavio78,
Flo77, fnagai, fobos3, fogh1, fouafouadougou, francaisr0wlet, Francis, franck, FrankP, Froggieboy,
fudede, Fugu, fukudamasanori, Fukuko, funghsu, furagwa, fuyushika, G3_79, gaialoro, Gardenia,
GenbuNoMiko17, genericdave, Genie, gheyret, Gianpon, gillux, gina, gltapps, gnomebubble, Gobomaru,
gofronty, gomaring, gomihog, goodlearner, gouveaj, gracefully, gracehero, grantortino, Grayster,
Green03, greentuffet, Greysea, GreySquirrel, grindeldore, gritbergoint, Gruzilkin, guichi, guijiu,
Guilmaeire, guimihanui, guskant, gustonrankin, gutsylion, gwend, gyokusen, h_aibe, Hachiko, HAGNi,
hallelujahaluya, Halyna, hambird, hanadokei, handsomelyian, Hans07, hansolo, HappyMidnight,
Harpagornes, Hartvi, haruka, HARUMI, hasentier, Hashimoto, hasnadinar, Hautis, Hayabusa, hcougar,
hectorvk, Heinz, Hekima, Helio, HeliumNeon_, helmfer, heppoko1987, herbalhillside, Hertz, Hic_Space,
Hidari_v, hide1105, HidekiX, hidemat, hiepvn, hige, higehiru, Hikari, Hikaru, Hime, hinahina,
Hirame, Hirashiki, hiroki1988, HirotoH, hiroy, hitori37, hjcccompany, hkfreddy, hoanghiep, HOK,
hongsly, HoptoDot, hoshi3914, hotakka7237, Hotaru, HotaruIka, HOTL628912, hounoki, hrin, Hsne,
huangfen, huizi99, hujiujs, human600, hutian, hyonsoku, Hypat, hzy980512, Ianagisacos, igarashi27,
Ignoto, igyou_hime, ihdh, ii_desu, IJamLegend, IllumiZ, Ilssear, Imp, Inari, INatsumeI, IndigoLily,
IndoBharat, indoraq, inhisoka, Inoue, Inu, iocanus, iris, Ishao, iskra, islandisto, ispinoz, isteu,
ITA, Iwashi, izimekko, jackhayes, james2c19v, jamesforsyth, Jamez_Bender, jan_OkulaJu, janTuki,
japaliano, Japanfan, jarbv, Jaroslav_Dubo123, JASmin1234, jasumasa, jathonjet, jaurk, javo,
jayefes65, jayjaying, jaystarkey, jbermudes, jcgillet, JCoram, jd, jDub, jea310, jean49,
jehaislescookies, jehosha, jellorage, jessie0422, Jewel, JGGG, Jhack, JimBreen, JimiYoru, jirkak,
jiwajiwa, jj1bdx, jjtats, jkao, jkyochen, jmdesp, jmdm78, jmelex, jmolina116, JoeCool, joejames,
joelparizi, joeycrunch, Johannes_S, jojii, Jondel, joo01, Josephlingo, jovecidasilva, jpshepherd,
jth, juamoran, judify, Juergen, jungsd77, junjun1990, juno, KabukiGurl, Kaede, KAGEMUSHA, Kaguya,
kaistanb, Kaizo, Kalamunda, kalle, kalm, kame, Kamelio, kamikun, KamishiroRin, kamojun,
kamuinosekai, kanameyu, Kanmuri, kanochan, kansaijesse, Karei, KarenBrilhante, karv, Katjo_Mencanto,
katleen, Katsuo, katzensprung, kawaii, Kaze_Senshi, kazenochikara, Kazuki278, Kazune, keaupuni,
kebukebu, kedymera, keira_n, keita, kemushi69, Kenbi93, kenji_yamada50, kenken, kensan, kerbear407,
ketumarudashi, kevmark, keybow, KF, kheldarz, Khengi, Khirthash, khornetto, ki, Kikaigo, killer4o,
KimiP, kino, Kiraness, Kirisu, KISEKI, Kisu, Kitsuneko, Kiui, KK_kaku_, Klemensas, klismangok, kmt,
knz04, koachi, koba, koenfoo, Kojimano, konekoneko, konrad509, KonstantinLukas, koodelka, koosy,
kopplex, Korekorin, Kori, kotik, kotobaboke, kotobuki, kotonoha, kotowaza, koyoi, kris514, krisaore,
krishananth, krofna, KTCXMX, kubaw32, Kuddy, Kujira, kumiko64, kuntzsch, kurisutofu, kurkoski,
KuroiKarasu, kurono966, kuroyukihime, kuwasiku, kyleadrian10, kylecito, kylewii, Kyogoku, Lachy,
laichu, Lajos_H, Lakeseayesno, Lalourquieta, larsonnoah, lasolaco, Lathean, Lazlord, leafjensen,
Lebensfreude, Leedihuzur, Leeloobastet, LeeSooHa, legume, Leolaaziano, leonardo, Leonroz, Leopard,
Leto801, Levi_Luowei, LeviHighway, liaison, liangh, Likoris, Lily_at_School, Lin, LinguisticFusion,
liszt, Lith, littlemoonfishy, LittleWhole, Livonor, LK, Lonely_cup_noodle, lordfrikk, LouiseRatty,
lowteq, LPo, LU_Taita, lucasmg123, lucasrocha1, Luciferous, luckymaxwell, LugoIlmer, Lukman, Lumi,
lumimi, luna, lunazawa, lunefumet, Luornu, Lurid, m1224090, macromonas, madoromi, Maguro, maidodo,
Maisha, maiya, majidbabazadeh, Maldito_Aficionado, mamat, mandel59, mangelojac, manjar, maple,
Mar1L, marcelostockle, MarcusAseth, Mari, Mari_Taguchi, marifin, mariko, marilynbg, mark929,
marloncori, Marshmallow, marshmallowcat, marshrutka03, martenh, martinnicholson, Masa, Masahiro,
masamimendo, Masatami, masayu36, mashi, Mashuruzu, Masnuti, masukumoetene, masumi052, matheushjs,
MathKay, MatiosDD3, matsu712, Max_San, Maxaten1, may, maya_jura, mayok, Mayu172, mayutaka8985, MdMV,
Mdvalliant, megamanenm, meiko452, melaya_520, Melimelo, meloncurtains, Melvin05, MementoMorie, Meow,
meow88, merias, mermaidmiho, MethodGT, mfabian, michaelstercero, michelnialon, Mijinnko,
mikkadegatto, miku, mimi, minatsou, minekai, mingri, Minorojo, minshirui, miragejp, Mirian, MisaelG,
mishiki, MisterTrouser, Mitsukii, Miyamoto, MiyaUna, miyumi, mizuiro, MK, MMi, mochico, Mochimochi3,
modelqueen13, mogeyama, Mokurai, moliapo, momomonkey, Monde, mookeee, Morg, moto, moxy, Mr_Tombs,
MrBaman, MrJuice, Mrpopo, mrtaistoi, mrwednesday, MsFixer, mshins0925, murilozanini, Mustafa_,
mystertee, NadiaMar, nakaharan5, NakaharaSensei, nakazawa, nakinyan, NamaeNoSaikuru, Namikaze,
nanananayon, nanbanjin, NappeunKkum, Narumi, narunaru, natexh, natsume, NCC1701, nebby, necoyangi,
negichan, neko285, neko85, Nekonari, nekouma, Nemo, newt, ngkhiem, nhanquinho, nickyeow,
Nicolas_Raoul, Nicolask, niconiko, NigerianSmiths, nihonjin, Nihonjinn, Nihonkage, nihonokage,
niiiico, nikacchi, ninefi, Ninja, Nishikigoi, Nishin, Njohnston, nknight, nnaffu, NNON, NoahAB,
Nochime, NoDupond, noitartsinimda, nomsequitur, nonong, nopelm, NoraJae, nuclearmaple, nwt,
nxvjjang, nyampo, nysjisi, Nzak9, Objectivesea, Oblivious, obsessed_polyglot, octobaguette,
odango_daisuki, oibole084, ok_jp, oliveroil, oliviya, ollie, omawarisan, omi31415, one_line, onkobo,
ookii_risu, opalandwoof, OrangeTart, orcrist, orionthehunter, orlandel, oruam, orzage, osakaben3000,
osprell, ouyangxinwei, oxioxigen, oyd11, pabik, pabloignacio, Pain, pancaketurkey, pandrecespedes,
paradoxa4, Parallax, Patissier, pe_chan, pedrocga1, pekerappo, Pengaterch, pergpau,
Pfirsichbaeumchen, phenomenol, phiz, phoonaz, PiediNudi, pierrephi, pika0729, pingpong_pchk,
pinkfreud, pipus_net, piterkeo, pititnatole, piwi, pllim, polm, polyhecksglot, Popolon,
Positroniczero, Ppjet6, pqrwte, Priyesh, Profpatsch, PsychoBear, psykomies, ptitan, pullnosemans,
purehearted, purichan, qahwa, qana, qcomplex5, QJTX, qslg, Quazel, queenie, quicksanddiver,
Quilombola_Knight, Quonpi, Rabbit, rachie, raeldor, rafmagon, rainbow4us, rainbyte, RaindeLion,
Rainnye, rambolicous, ramen_icastico, ranmaru, raoulduke813, raqreqentba, ratatat, raton, Ratsuke,
RaveRat, raychsy, Raymondmyman, rbbrbb, rdgscratch, Rebeca, regambit, reif0nalself, reiji, relily,
remo, renem2185, Rentaro_YOSHIDUMI, Renzonokuken, reubengrant6, rfo55oliveira, Ricardo14,
RicardoFoxx, riccioberto, Rie1023, Rie9533, Rikkel, Riko, RipTheJacker, riumutu, rizkisaid, rkkondo,
rmgao, robbieheslop, rockelle, rocky6959, RockyRocky, roeschter, RoiOfTheSuisse, rosa_chinensis,
RoseTech, Rovo, rul, runawaytiger, russjohnson09, ruyl, ryanthewired, ryanwhiting, ryanwoo, ryjkd,
ryosuke, RyosukeTaniuchi, RYutaka, ryuwryyy, RYZIGER, sabretou, SadeN, sadgravy, saeb, saekishinya,
sakifan, sakina, SakuraSound, salikh, Same, Samer, Samghost, Sango, Saponutti, saradayo, sato9,
Satori, satosi, saturo, sava, Sawara, say123, SbrAkr, Sc1ence, Schiller, scornfulpen, Scott,
Scrtbook, Scuba, Seael, seanbeeson, sebek5000, SeeVogel, send2dag, senorsmile, Septum4534, Serag123,
serendipity42, Sereptie, Serujio, sestersparrow, Sethlang, Settler, Sh12, sh5555, shabana1707,
Shadd, shadyray601, Shake, shanghainese, sharptoothed, shebai, Shiawase, shiba80, shibaddict,
shiboy, Shigure, Shiki, shinigami016, Shiomizukidesu, shiosai1031, Shirokumaotoko, shiruchi,
Shishamo, shishikyuu, shou1984, Shounen, Shujinko, shusseki, shuuzui__i, sicerabibax, sifhg,
Siganiv, sigfrido, Silja, Sim5634, Simplemind, Sir, SirCourgette, sirpoot, Sisyphe_heureux,
sixtynine, skanne, Skaty, skylarking, sleepcows, slovakia25, small_snow, smalleye86, smallsmiles,
smilekostik, Snout, so186, sodajuice, softtoffol, soilblue, Sol, Solurix, SomeHungryBois, Sonata,
Sonix, Sorgan, sou, soueihin, southern_summer, Spamster, SPENSER, stao, stefanemail, stekosan,
StephenCase, stephenmac7, stephenmk, stoise, stonyn, stuartcarter, stupiddog, sugisaki, sugoisensei,
suika, suitchic, sulfate0082, summer, Sumyjkl, sunflower, sunislife, superbolo, superlearn,
Sushiman, suu, Suzumeya_Meiya, Swift, sysko, szaby78, szeretlek, tacbac, Tacky, Tadafumi,
taisanboku, taiyou, takachan, Takashi, Take32, takimoto, Tako, Takuma, taltos, tamahome, Tamark,
tamas8352503, tamsanh, Tanaka, Tanikaz, TanukiKun, tape_ya, taro, tatoeba_mb, tatoebane, tatoerique,
tatp22, taylorbr, taylorbront, Teashrock, teazle, teddo_kuruuzu, Tekn33k, tekochan, Tenshi83,
tentochi, terrywallwork, terseverseper_se, Tesorium, Thanh, thayne, The_Eyes, The_Islands,
thebigcheese, TheDQN, thestargazer, thevikas, Thsuom, thuha0812, thyc244, TianLangQiQing, tigro1973,
tilotilo, tim1452, timfyler, TinyMarshmallow, titto98, tj3u, TN, Tobberoth, toby, togu,
tokochangirl, tokyomaths, tomkun01, tommy__san, tommy_san, tomo, tomvanilla, tontonton, tonygonz,
tonymanga83, torishima, totoroko, toubairei, tr54, TRANG, Trank, tregx23523, treskro3, trochal,
trotter, tsp_2, Tsubs, Tsuguho, tsukimori, Tup, turklehceleri, Turtlewax85, tutawomen,
Twisty_McMarx, Tximist, TY, tyober, tzik, uberclimber, ultrasaurus, ulumills, ulymarrero, umano,
ume_ame_neko, umi_lucie, Unaden, Unagi, Underhill, Uran, urro, Urusai, User110621, User19745,
User22901, User4611, User5916, User61587, User66423, User66813, User67230, User77813, User82312,
User93664, vaijiro, Val_lek, vanda_t, vashti, vastalto, Vaz1500, vbkun, vega12, vencxjo, verbum,
verdantyuu, vicky_arancia, vintokrutov, Virgilia, VirtuOZ, vitoreiji, vocaloidlover39, voodoo,
Vortarulo, VPZ, Vy, wabisabi, wakatyann630, Waldelfe, walter_scarborough, waltheof_Northumbria,
wanchen, wasabi, wasshoi, wat, watta, wea0, weal5300, wells, Wemix, wENNVaT, werli, WestofEden,
Wezel, Wilalagapanadolbonow, willthemiller, windra, Winterfall_0, wireman, wonkk, wool, wordmagic,
wrapman, x_meta, xakure, xallace, xamvolagis, Xaviertdl, xelus, xfarquaad, xtofu80, xylopoppo,
xyz_13, XZJqz, Yakuwari, Yamamoto_Noboru, yamashin, yamatt3, Yana_Umk, Yanahma, Yassan, yassh,
yasukuwa, yatomoya, yayoi, Yetiowin, yici, yippe, ymmtyuhei, yokota, yomamas, yomu, yone22, Yorwba,
yoshi44, Youmu970, YT, YueBei, yuiyu, yujin, Yuma_Choco, YumaSalty, Yumeki_sama, Yurufuwa, yurusu,
yuta3921, yuwash, yuya, z000, Zabeus, zachleigh, Zaghawa, zawtunlatt, ZETHorse, Zetsuji, Zhanas,
zhouj1955, zipangu, zogwarg, Zorak, zottip, zsrtrgh, zumbeispiel, zurajama, zweideutige
```
